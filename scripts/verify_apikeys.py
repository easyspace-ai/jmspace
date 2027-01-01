#!/usr/bin/env python3
"""Verify jm-daemon project API keys.

Starts only jm-daemon (single-domain) on a scratch port/data dir:
  - create via Console session (CSRF) and via master API; plaintext
    shown once, list shows prefix/last4 only, no plaintext/hash
  - key calls data API within scope; scope-out 403; cross-project
    403; unknown/revoked/expired 401 (revoke/expire immediate)
  - fn + AI gateway accept keys with functions/ai.chat scope,
    reject without
  - require_auth on: app token alone 401, API key bypasses the
    user gate within scope (documented machine-credential rule)
  - API key cannot manage keys/apps (403); audit log has
    create/use/deny/revoke with no plaintext anywhere
Then headless Chromium: Console API Keys tab renders, create a
key in the UI and see the one-time plaintext panel; screenshot
docs/screenshots/42-console-apikeys.png.

Run after `cargo build -p jm-daemon`.
"""
import base64
import glob
import json
import os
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
PORT = 18792
CDP_PORT = 19227
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-apikeys-data-")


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
                if http("GET", "/health")[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.2)
        else:
            raise RuntimeError("daemon did not come up")

        with open(os.path.join(DATA_DIR, "master-token")) as f:
            master = f.read().strip()
        mh = {"Authorization": f"Bearer {master}"}

        # Console session (for console-route creation + CSRF).
        status, headers, body = http("POST", "/console/login", {"token": master})
        check(status == 200, "console login ok")
        cookie = next((v for k, v in headers.items()
                       if k.lower() == "set-cookie"), "").split(";")[0]
        csrf = jbody(body)["csrf"]
        ch = {"Cookie": cookie, "X-CSRF-Token": csrf}

        # --- create: validation -------------------------------------
        status, _, _ = http("POST", "/api/console/projects/bitable/api-keys",
                            {"name": "x", "scopes": []}, ch)
        check(status == 400, "empty scopes rejected 400")
        status, _, _ = http("POST", "/api/console/projects/bitable/api-keys",
                            {"name": "x", "scopes": ["root"]}, ch)
        check(status == 400, "unknown scope rejected 400")
        status, _, _ = http("POST", "/api/console/projects/bitable/api-keys",
                            {"name": "", "scopes": ["data.kv"]}, ch)
        check(status == 400, "empty name rejected 400")
        status, _, _ = http("POST", "/api/console/projects/bitable/api-keys",
                            {"name": "x", "scopes": ["data.kv"]},
                            {"Cookie": cookie})
        check(status == 403, "create without CSRF rejected 403")

        status, _, body = http(
            "POST", "/api/console/projects/bitable/api-keys",
            {"name": "ci-sync", "scopes": ["data.kv", "data.collections"],
             "expires_in_days": 30}, ch)
        created = jbody(body)
        key = created["key"]
        check(status == 201 and key.startswith("jm_key_") and len(key) == 71,
              "console create returns jm_key_ plaintext once")
        check(created["api_key"]["prefix"] == key[:15]
              and created["api_key"]["last4"] == key[-4:]
              and created["api_key"]["status"] == "active"
              and created["api_key"]["expires_at"] > time.time(),
              "created metadata: prefix/last4/active/expiry")
        kh = {"Authorization": f"Bearer {key}"}

        # --- list: no plaintext, no hash ------------------------------
        status, _, body = http("GET", "/api/console/projects/bitable/api-keys",
                               headers=ch)
        listing = jbody(body)
        check(status == 200 and len(listing["api_keys"]) == 1
              and key.encode() not in body and b"key_hash" not in body,
              "list shows metadata only (no plaintext/hash)")
        check("data.kv" in listing["available_scopes"],
              "list advertises available scopes")

        # --- data API within / outside scope --------------------------
        status, _, _ = http("PUT", "/api/projects/bitable/kv/apikey-probe",
                            {"value": {"n": 7}}, kh)
        check(status == 200, "key writes kv within scope")
        status, _, body = http("GET", "/api/projects/bitable/kv/apikey-probe",
                               headers=kh)
        check(status == 200 and jbody(body)["value"]["n"] == 7,
              "key reads kv within scope")
        status, _, _ = http("POST", "/api/projects/bitable/files",
                            {"name": "x.txt", "data_url": "data:text/plain;base64,aGk="},
                            kh)
        check(status == 403, "scope-out (files) 403")
        status, _, _ = http("GET", "/api/projects/notes/kv/apikey-probe",
                            headers=kh)
        check(status == 403, "cross-project 403")
        status, _, _ = http("GET", "/api/projects/bitable/kv/apikey-probe",
                            headers={"Authorization": "Bearer jm_key_" + "0" * 64})
        check(status == 401, "unknown key 401")
        status, _, body = http("GET", "/api/console/projects/bitable/api-keys",
                               headers=ch)
        check(jbody(body)["api_keys"][0]["last_used_at"],
              "last_used_at recorded")

        # --- fn + AI scope gates --------------------------------------
        status, _, _ = http("GET", "/api/projects/bitable/fn/stats", headers=kh)
        check(status == 403, "fn without functions scope 403")
        status, _, _ = http("GET", "/api/ai/status", headers=kh)
        check(status == 403, "ai without ai.chat scope 403")
        status, _, body = http(
            "POST", "/api/projects/bitable/api-keys",
            {"name": "fn-ai", "scopes": ["functions", "ai.chat"]}, mh)
        key2 = jbody(body)["key"]
        kh2 = {"Authorization": f"Bearer {key2}"}
        check(status == 201, "master API create ok")
        status, _, _ = http("GET", "/api/projects/bitable/fn/stats", headers=kh2)
        check(status == 200, "fn with functions scope 200")
        status, _, _ = http("GET", "/api/ai/status", headers=kh2)
        check(status == 200, "ai status with ai.chat scope 200")

        # --- key cannot manage keys/apps -------------------------------
        status, _, _ = http("POST", "/api/projects/bitable/api-keys",
                            {"name": "evil", "scopes": ["data.kv"]}, kh)
        check(status == 403, "api key cannot create api keys 403")
        status, _, _ = http("GET", "/api/console/projects/bitable/api-keys",
                            headers=kh)
        check(status == 401, "api key cannot use console API 401")

        # --- require_auth bypass (machine credential) ------------------
        status, _, _ = http("PUT",
                            "/api/console/projects/bitable/auth-settings",
                            {"require_auth": True}, ch)
        check(status == 200, "require_auth enabled via console")
        import re
        status, _, body = http("GET", "/apps/bitable/")
        m = re.search(rb'__JM_APP__=\{[^}]*token:"([^"]+)"', body)
        bh = {"Authorization": "Bearer " + m.group(1).decode()}
        status, _, body = http("GET", "/api/projects/bitable/kv/apikey-probe",
                               headers=bh)
        check(status == 401 and jbody(body).get("code") == "auth_required",
              "require_auth: app token alone 401 auth_required")
        status, _, _ = http("GET", "/api/projects/bitable/kv/apikey-probe",
                            headers=kh)
        check(status == 200, "require_auth: api key bypasses user gate in scope")
        status, _, _ = http("POST", "/api/projects/bitable/files",
                            {"name": "x.txt", "data_url": "data:text/plain;base64,aGk="},
                            kh)
        check(status == 403, "require_auth bypass still scope-bound 403")
        http("PUT", "/api/console/projects/bitable/auth-settings",
             {"require_auth": False}, ch)

        # --- expiry + revoke immediate ---------------------------------
        status, _, body = http(
            "POST", "/api/projects/bitable/api-keys",
            {"name": "short", "scopes": ["data.kv"],
             "expires_at": int(time.time()) + 2}, mh)
        short = jbody(body)
        sh = {"Authorization": f"Bearer {short['key']}"}
        status, _, _ = http("GET", "/api/projects/bitable/kv/apikey-probe",
                            headers=sh)
        check(status == 200, "short-lived key works before expiry")
        time.sleep(2.2)
        status, _, body = http("GET", "/api/projects/bitable/kv/apikey-probe",
                               headers=sh)
        check(status == 401 and "expired" in jbody(body)["error"],
              "expired key 401")

        key_id = created["api_key"]["id"]
        status, _, body = http(
            "DELETE", f"/api/console/projects/bitable/api-keys/{key_id}",
            headers=ch)
        check(status == 200 and jbody(body)["api_key"]["status"] == "revoked",
              "revoke via console")
        status, _, body = http("GET", "/api/projects/bitable/kv/apikey-probe",
                               headers=kh)
        check(status == 401 and "revoked" in jbody(body)["error"],
              "revoked key immediately 401")

        # --- audit log: events present, plaintext absent ----------------
        time.sleep(0.8)  # log writer batch
        status, _, body = http("GET", "/api/logs?source=apikey&limit=100",
                               headers=mh)
        logs = jbody(body)
        msgs = [row["message"] for row in logs["logs"]]
        check(status == 200 and any("created" in x for x in msgs)
              and any("used" in x for x in msgs)
              and any("denied" in x for x in msgs)
              and any("revoked" in x for x in msgs),
              f"audit log has create/use/deny/revoke ({msgs[:6]})")
        check(key.encode() not in body and key2.encode() not in body
              and short["key"].encode() not in body,
              "no plaintext key in audit log")

        # --- console UI --------------------------------------------------
        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}", "--window-size=1280,900",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-')}",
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
        cdp.call("Page.navigate", url=f"{ORIGIN}/console")
        cdp.wait_for("document.getElementById('login-token')", "console login shown")
        cdp.eval(f"document.getElementById('login-token').value = {json.dumps(master)};"
                 "document.getElementById('login-btn').click(); true")
        cdp.wait_for("document.getElementById('app-view').style.display === 'block'",
                     "console entered")
        cdp.eval("document.querySelector('#nav button[data-tab=\"apikeys\"]').click(); true")
        cdp.wait_for("document.getElementById('tab-apikeys').innerText.includes('ci-sync')",
                     "api keys list rendered (ci-sync)")
        cdp.eval("document.getElementById('apikeys-project').value = 'bitable';"
                 "document.getElementById('apikeys-project').dispatchEvent(new Event('change')); true")
        cdp.wait_for("document.getElementById('apikey-create')", "create form rendered")
        cdp.eval("document.getElementById('apikey-new-name').value = 'ui-key';"
                 "document.querySelector('.apikey-scope[value=\"data.kv\"]').checked = true;"
                 "document.getElementById('apikey-create').click(); true")
        cdp.wait_for("document.getElementById('apikey-plaintext') && "
                     "document.getElementById('apikey-plaintext').value.startsWith('jm_key_')",
                     "one-time plaintext panel shown after UI create")
        time.sleep(0.6)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/42-console-apikeys.png"))
        print("ALL API KEY CHECKS PASSED")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()
        try:
            out, _ = daemon.communicate(timeout=5)
            print("--- daemon tail ---")
            print("\n".join((out or "").splitlines()[-5:]))
        except Exception:
            daemon.kill()


if __name__ == "__main__":
    main()
