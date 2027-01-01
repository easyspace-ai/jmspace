#!/usr/bin/env python3
"""Verify auth email verification + password reset + registration
policy (night slice 20).

Daemon in single-domain mode + mock SMTP server, then:
  - bootstrap admin born verified, no mail; second user gets a
    verification mail, optional policy still lets them log in
  - verify token: wrong/reused rejected, correct marks verified
  - required policy: register returns no session, login 403
    email_unverified, resend invalidates the old link, new link
    verifies and login passes
  - expired token rejected; Console manual verify is the fallback
  - password reset: uniform response for known/unknown email
    (no enumeration), mail link resets, all sessions revoked,
    token reuse rejected
  - invite policy: no/bad code 403, Console invite works once,
    reuse/revoked rejected; closed policy 403, Console create ok
  - restart without SMTP: required degrades (session issued),
    reset request says mail not configured, manual paths work
  - Chromium: bitable login gate forgot-password mode; Console
    users tab shows policies + invites
Screenshots: 59-bitable-forgot.png, 60-console-auth-policy.png.
Run after `cargo build -p jm-daemon` and building apps/bitable.
"""
import base64
import glob
import json
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18791
CDP_PORT = 19226
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-auth-email-")

# ---- mock SMTP (accept loop, captures DATA) -------------------------------
smtp_data = []


def smtp_conn(conn):
    f = conn.makefile("rb")

    def send(line):
        conn.sendall((line + "\r\n").encode())

    send("220 mock.local ESMTP")
    in_data = False
    while True:
        raw = f.readline()
        if not raw:
            break
        line = raw.decode(errors="replace").rstrip("\r\n")
        if in_data:
            if line == ".":
                in_data = False
                send("250 queued")
            else:
                smtp_data.append(line)
            continue
        upper = line.upper()
        if upper.startswith(("EHLO", "HELO")):
            send("250-mock.local")
            send("250 AUTH PLAIN LOGIN")
        elif upper.startswith("AUTH"):
            send("235 authenticated")
        elif upper == "DATA":
            in_data = True
            send("354 end with .")
        elif upper == "QUIT":
            send("221 bye")
            break
        else:
            send("250 ok")
    conn.close()


def smtp_server(sock):
    while True:
        try:
            conn, _ = sock.accept()
        except OSError:
            return
        threading.Thread(target=smtp_conn, args=(conn,), daemon=True).start()


smtp_sock = socket.socket()
smtp_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
smtp_sock.bind(("127.0.0.1", 0))
smtp_sock.listen(5)
SMTP_PORT = smtp_sock.getsockname()[1]
threading.Thread(target=smtp_server, args=(smtp_sock,), daemon=True).start()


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


def mail_token(kind, since=0):
    """Latest /auth/<kind>?...token= link captured by mock SMTP."""
    pat = re.compile(rf"/auth/{kind}\?project=([\w-]+)&token=([\w-]+)")
    deadline = time.time() + 10
    while time.time() < deadline:
        hits = [m for line in smtp_data[since:] for m in [pat.search(line)] if m]
        if hits:
            return hits[-1].group(2)
        time.sleep(0.1)
    raise AssertionError(f"FAIL: no {kind} mail captured")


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


def start_daemon(with_smtp):
    env = dict(os.environ)
    if with_smtp:
        env.update({
            "JM_SMTP_HOST": "127.0.0.1",
            "JM_SMTP_PORT": str(SMTP_PORT),
            "JM_SMTP_SECURITY": "none",
            "JM_SMTP_FROM": "noreply@example.com",
        })
    else:
        for k in list(env):
            if k.startswith("JM_SMTP_"):
                del env[k]
    proc = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", os.path.join(ROOT, "apps"),
         "--single-domain", "--public-url", ORIGIN],
        env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    for _ in range(50):
        try:
            if http("GET", "/health")[0] == 200:
                return proc
        except Exception:
            pass
        time.sleep(0.2)
    raise RuntimeError("daemon did not come up")


def main():
    daemon = start_daemon(with_smtp=True)
    chrome = None
    try:
        bh = {"Authorization": f"Bearer {app_token('bitable')}"}
        auth = "/api/projects/bitable/auth"

        status, _, body = http("GET", f"{auth}/config", headers=bh)
        cfg = jbody(body)
        check(status == 200 and cfg["mail_configured"] is True
              and cfg["registration"] == "open"
              and cfg["verify_policy"] == "optional",
              "config exposes policy + mail_configured")

        # bootstrap admin born verified, no verification mail
        mark = len(smtp_data)
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "alice@example.com",
                                "password": "alice-pass-123"}, bh)
        alice = jbody(body)
        check(status == 201 and alice["user"]["email_verified"] is True,
              "bootstrap admin born verified")
        time.sleep(0.5)
        check(len(smtp_data) == mark, "no verification mail for bootstrap admin")

        # bob: optional policy -> session issued, mail sent, unverified
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "bob@example.com",
                                "password": "bob-pass-123"}, bh)
        bob = jbody(body)
        check(status == 201 and bob["user"]["email_verified"] is False
              and bob.get("session_token"),
              "optional policy: unverified user still gets session")
        bob_token = mail_token("verify")
        status, _, _ = http("POST", f"{auth}/login",
                            {"email": "bob@example.com",
                             "password": "bob-pass-123"}, bh)
        check(status == 200, "optional policy: unverified login allowed")
        status, _, body = http("POST", f"{auth}/verify",
                               {"token": "jm_vrf_wrong"}, bh)
        check(status == 400 and jbody(body)["code"] == "token_invalid",
              "wrong verify token rejected")
        # verify works without app token (mail link credential)
        status, _, body = http("POST", f"{auth}/verify", {"token": bob_token})
        check(status == 200 and jbody(body)["email_verified"] is True,
              "verify link token verifies without app token")
        status, _, _ = http("POST", f"{auth}/verify", {"token": bob_token})
        check(status == 400, "verify token reuse rejected")
        status, _, body = http("GET", f"{auth}/me",
                               headers={**bh,
                                        "X-JM-User-Session": bob["session_token"]})
        check(jbody(body)["user"]["email_verified"] is True,
              "me shows verified after link click")

        # console session for policy changes
        status, headers, body = http("POST", "/console/login",
                                     {"token": master_token()})
        cookie = next(v for k, v in headers.items()
                      if k.lower() == "set-cookie").split(";")[0]
        csrf = jbody(body)["csrf"]
        ch = {"Cookie": cookie, "X-CSRF-Token": csrf}
        settings = "/api/console/projects/bitable/auth-settings"
        status, _, body = http("PUT", settings, {"verify_policy": "required"}, ch)
        check(status == 200 and jbody(body)["verify_policy"] == "required",
              "console sets verify_policy=required")

        # carol: required -> no session, login blocked, resend rotates
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "carol@example.com",
                                "password": "carol-pass-123"}, bh)
        carol = jbody(body)
        check(status == 201 and carol.get("email_verification_required") is True
              and carol.get("verification_sent") is True
              and "session_token" not in carol,
              "required policy: register sends mail, no session")
        carol_token1 = mail_token("verify")
        status, _, body = http("POST", f"{auth}/login",
                               {"email": "carol@example.com",
                                "password": "carol-pass-123"}, bh)
        check(status == 403 and jbody(body)["code"] == "email_unverified",
              "required policy: unverified login 403 email_unverified")
        mark = len(smtp_data)
        status, _, body = http("POST", f"{auth}/resend-verification",
                               {"email": "carol@example.com"}, bh)
        check(status == 200 and jbody(body)["ok"] is True, "resend uniform ok")
        carol_token2 = mail_token("verify", since=mark)
        check(carol_token2 != carol_token1, "resend issues a fresh token")
        status, _, _ = http("POST", f"{auth}/verify", {"token": carol_token1})
        check(status == 400, "old verify link invalidated by resend")
        status, _, _ = http("POST", f"{auth}/verify", {"token": carol_token2})
        check(status == 200, "new verify link works")
        status, _, _ = http("POST", f"{auth}/login",
                            {"email": "carol@example.com",
                             "password": "carol-pass-123"}, bh)
        check(status == 200, "verified user logs in under required policy")

        # expired token + console manual verify fallback
        status, _, _ = http("POST", f"{auth}/register",
                            {"email": "dave@example.com",
                             "password": "dave-pass-123"}, bh)
        check(status == 201, "dave registered under required policy")
        dave_token = mail_token("verify")
        db = sqlite3.connect(os.path.join(DATA_DIR, "projects/bitable.db"))
        db.execute("UPDATE auth_tokens SET expires_at = 1 WHERE purpose='verify'")
        db.commit()
        db.close()
        status, _, _ = http("POST", f"{auth}/verify", {"token": dave_token})
        check(status == 400, "expired verify token rejected")
        status, _, body = http("GET", "/api/console/projects/bitable/users",
                               headers={"Cookie": cookie})
        users = {u["email"]: u for u in jbody(body)["users"]}
        check(users["dave@example.com"]["email_verified"] is False
              and jbody(body)["registration"] == "open"
              and jbody(body)["mail_configured"] is True,
              "console users show verified state + policy")
        status, _, body = http(
            "PATCH",
            f"/api/console/projects/bitable/users/{users['dave@example.com']['id']}",
            {"email_verified": True}, ch)
        check(status == 200 and jbody(body)["user"]["email_verified"] is True,
              "console manual verify works")
        status, _, _ = http("POST", f"{auth}/login",
                            {"email": "dave@example.com",
                             "password": "dave-pass-123"}, bh)
        check(status == 200, "manually verified user logs in")

        # password reset: uniform, sessions revoked, reuse rejected
        s1, _, b1 = http("POST", f"{auth}/password-reset/request",
                         {"email": "bob@example.com"}, bh)
        s2, _, b2 = http("POST", f"{auth}/password-reset/request",
                         {"email": "ghost@example.com"}, bh)
        check(s1 == s2 == 200 and jbody(b1)["note"] == jbody(b2)["note"],
              "reset request uniform for known/unknown email")
        reset_token = mail_token("reset")
        status, _, _ = http("POST", f"{auth}/password-reset/confirm",
                            {"token": reset_token, "new_password": "short"})
        check(status == 400, "reset weak password rejected (token kept)")
        status, _, body = http("POST", f"{auth}/password-reset/confirm",
                               {"token": reset_token,
                                "new_password": "bob-new-pass-456"})
        check(status == 200 and jbody(body)["ok"] is True,
              "reset confirm sets new password")
        status, _, _ = http("GET", f"{auth}/me",
                            headers={**bh,
                                     "X-JM-User-Session": bob["session_token"]})
        check(status == 401, "reset revokes all sessions")
        status, _, _ = http("POST", f"{auth}/login",
                            {"email": "bob@example.com",
                             "password": "bob-pass-123"}, bh)
        check(status == 401, "old password no longer works")
        status, _, _ = http("POST", f"{auth}/login",
                            {"email": "bob@example.com",
                             "password": "bob-new-pass-456"}, bh)
        check(status == 200, "new password logs in")
        status, _, _ = http("POST", f"{auth}/password-reset/confirm",
                            {"token": reset_token,
                             "new_password": "bob-third-pass-789"})
        check(status == 400, "reset token reuse rejected")

        # invite policy
        http("PUT", settings,
             {"registration": "invite", "verify_policy": "optional"}, ch)
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "erin@example.com",
                                "password": "erin-pass-123"}, bh)
        check(status == 403 and jbody(body)["code"] == "invite_invalid",
              "invite policy: no code rejected")
        status, _, body = http("POST", "/api/console/projects/bitable/invites",
                               {"note": "给 Erin", "max_uses": 1}, ch)
        invite = jbody(body)["invite"]
        check(status == 200 and invite["code"].startswith("jm-inv-"),
              "console generates invite code (shown once)")
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "erin@example.com",
                                "password": "erin-pass-123",
                                "invite_code": invite["code"]}, bh)
        check(status == 201 and jbody(body).get("session_token"),
              "invite code registers")
        status, _, _ = http("POST", f"{auth}/register",
                            {"email": "frank@example.com",
                             "password": "frank-pass-123",
                             "invite_code": invite["code"]}, bh)
        check(status == 403, "exhausted invite code rejected")
        status, _, body = http("POST", "/api/console/projects/bitable/invites",
                               {"note": "revoke me"}, ch)
        inv2 = jbody(body)["invite"]
        status, _, _ = http(
            "DELETE", f"/api/console/projects/bitable/invites/{inv2['id']}",
            headers=ch)
        check(status == 200, "console revokes invite")
        status, _, _ = http("POST", f"{auth}/register",
                            {"email": "frank@example.com",
                             "password": "frank-pass-123",
                             "invite_code": inv2["code"]}, bh)
        check(status == 403, "revoked invite code rejected")

        # closed policy + console create still works
        http("PUT", settings, {"registration": "closed"}, ch)
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "frank@example.com",
                                "password": "frank-pass-123"}, bh)
        check(status == 403 and jbody(body)["code"] == "registration_closed",
              "closed policy rejects registration")
        status, _, body = http("POST", "/api/console/projects/bitable/users",
                               {"email": "frank@example.com",
                                "password": "frank-pass-123"}, ch)
        check(status == 200
              and jbody(body)["user"]["email_verified"] is True,
              "console-created user born verified under closed policy")
        http("PUT", settings,
             {"registration": "open", "verify_policy": "required",
              "require_auth": True}, ch)

        # --- restart without SMTP: explicit degradation -------------
        daemon.terminate()
        daemon.wait(timeout=5)
        daemon = start_daemon(with_smtp=False)
        bh = {"Authorization": f"Bearer {app_token('bitable')}"}
        status, _, body = http("GET", f"{auth}/config", headers=bh)
        check(jbody(body)["mail_configured"] is False,
              "config reports mail not configured after restart")
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "grace@example.com",
                                "password": "grace-pass-123"}, bh)
        grace = jbody(body)
        check(status == 201 and grace.get("session_token")
              and grace["user"]["email_verified"] is False,
              "required degrades without SMTP: session still issued")
        status, _, body = http("POST", f"{auth}/password-reset/request",
                               {"email": "grace@example.com"}, bh)
        check(status == 200 and jbody(body)["mail_configured"] is False
              and "未配置" in jbody(body)["note"],
              "reset request degrades explicitly without SMTP")

        # --- Chromium: login gate forgot + console policy -----------
        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}", "--window-size=1280,900",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-authmail-')}",
             "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        targets = None
        for _ in range(50):
            try:
                with urllib.request.urlopen(
                        f"http://127.0.0.1:{CDP_PORT}/json/list", timeout=3) as r:
                    targets = json.load(r)
                break
            except Exception:
                time.sleep(0.3)
        page = next(t for t in targets if t["type"] == "page")
        cdp = Cdp(page["webSocketDebuggerUrl"])
        cdp.call("Page.enable")
        cdp.call("Page.navigate", url=f"{ORIGIN}/apps/bitable/")
        cdp.wait_for("document.getElementById('jm-login-overlay')",
                     "login gate appears")
        cdp.wait_for(
            "document.getElementById('jm-login-forgot').textContent.includes('未配置')",
            "gate notes mail not configured")
        cdp.eval("document.getElementById('jm-login-forgot').click(); true")
        cdp.wait_for(
            "document.getElementById('jm-login-submit').textContent.includes('重置')",
            "forgot mode shows reset submit")
        cdp.eval(
            "document.getElementById('jm-login-email').value='alice@example.com';"
            "document.getElementById('jm-login-submit').click(); true")
        cdp.wait_for(
            "document.getElementById('jm-login-note').style.display === 'block'",
            "forgot submit shows uniform note")
        time.sleep(0.5)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/59-bitable-forgot.png"))

        cdp.call("Page.navigate", url=f"{ORIGIN}/console")
        cdp.wait_for("document.getElementById('login-token')", "console login")
        cdp.eval(
            f"document.getElementById('login-token').value = {json.dumps(master_token())};"
            "document.getElementById('login-btn').click(); true")
        cdp.wait_for("document.getElementById('app-view').style.display === 'block'",
                     "console logged in")
        cdp.eval("document.querySelector('#nav button[data-tab=\"users\"]').click(); true")
        cdp.wait_for("document.getElementById('users-project')", "users tab")
        cdp.eval(
            "const s=document.getElementById('users-project');"
            "if(s.value!=='bitable'){s.value='bitable';s.dispatchEvent(new Event('change'));}"
            " true")
        cdp.wait_for(
            "document.getElementById('tab-users').innerText.includes('邀请码') && "
            "document.getElementById('tab-users').innerText.includes('邮箱已验证')",
            "console users tab shows policy + invites + verified state")
        time.sleep(0.6)
        cdp.screenshot(os.path.join(
            ROOT, "docs/screenshots/60-console-auth-policy.png"))

        print("\nALL AUTH EMAIL CHECKS PASSED")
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
