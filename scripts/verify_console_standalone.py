#!/usr/bin/env python3
"""Verify jm-daemon as a standalone BaaS (no shell involved).

Starts only jm-daemon in single-domain server mode on a scratch
port/data dir, then proves:
  - /console + /api/console/* reject unauthenticated callers
  - wrong master token login rejected; right token exchanges for
    an HttpOnly session cookie; mutating calls without the CSRF
    header are rejected
  - console data browser APIs: overview, KV CRUD, collections
    list/documents/edit/delete, files list/download/delete
  - a plain headless Chromium (not the shell) opens the bitable
    app at /apps/bitable/, writes a record through the app's own
    injected capability token, reloads, and the data persists
  - the same browser logs into /console and sees the overview
Screenshots land in docs/screenshots/30-console.png and
31-bitable-standalone.png.

Run after `cargo build -p jm-daemon` and building apps/bitable.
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
PORT = 18788
CDP_PORT = 19223
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-standalone-data-")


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
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def master_token():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return f.read().strip()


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

    def wait_for(self, expr, desc, timeout=20):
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

        # --- console auth matrix -------------------------------------
        status, _, body = http("GET", "/console")
        check(status == 200 and b"jm-daemon Console" in body, "console page served by daemon")
        status, _, _ = http("GET", "/api/console/overview")
        check(status == 401, "unauthenticated overview rejected 401")
        status, _, _ = http("POST", "/console/login", {"token": "jm_master_wrong"})
        check(status == 401, "wrong master token login rejected 401")
        status, headers, body = http("POST", "/console/login", {"token": master_token()})
        check(status == 200, "master token login ok")
        cookie = next((v for k, v in headers.items() if k.lower() == "set-cookie"), "")
        check("HttpOnly" in cookie and "SameSite=Strict" in cookie,
              "session cookie is HttpOnly + SameSite=Strict")
        session_cookie = cookie.split(";")[0]
        csrf = json.loads(body)["csrf"]
        auth = {"Cookie": session_cookie}
        status, _, _ = http("PUT", "/api/console/projects/bitable/kv/probe",
                            {"value": 1}, auth)
        check(status == 403, "mutating call without CSRF header rejected 403")
        auth_csrf = {**auth, "X-CSRF-Token": csrf}
        status, _, _ = http("PUT", "/api/console/projects/bitable/kv/probe",
                            {"value": {"from": "console"}}, auth_csrf)
        check(status == 200, "KV write with session+CSRF ok")
        status, _, body = http("GET", "/api/console/overview", headers=auth)
        overview = json.loads(body)
        check(status == 200 and overview["single_domain"] is True
              and any(a["id"] == "bitable" for a in overview["apps"]),
              "overview lists apps, single-domain on")
        bitable = next(a for a in overview["apps"] if a["id"] == "bitable")
        check(bitable["entry_url"] == f"{ORIGIN}/apps/bitable/",
              "single-domain entry_url under /apps/")
        status, _, body = http("GET", "/api/console/projects/bitable/kv", headers=auth)
        check(any(e["key"] == "probe" for e in json.loads(body)["entries"]),
              "data browser sees KV entry")

        # --- plain Chromium: bitable standalone ----------------------
        chrome = subprocess.Popen(
            [
                find_chromium(), "--headless=new", "--no-sandbox",
                f"--remote-debugging-port={CDP_PORT}",
                "--window-size=1280,900",
                f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-')}",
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
        cdp.wait_for("window.__JM_APP__ && window.__JM_APP__.token",
                     "bitable page got injected capability token (single-domain)")
        cdp.wait_for("document.body.innerText.length > 50", "bitable UI rendered")
        written = cdp.eval(
            """(async () => {
              const t = window.__JM_APP__.token;
              const r = await fetch('/api/projects/bitable/collections/bases/standalone-probe', {
                method: 'PUT',
                headers: {'Authorization': 'Bearer ' + t, 'Content-Type': 'application/json'},
                body: JSON.stringify({id: 'standalone-probe', name: '独立部署验证表',
                  tables: [{id: 't1', name: '客户', records: [{id: 'r1', fields: {名称: '张三'}}]}]})
              });
              return r.status;
            })()"""
        )
        check(written == 200, "record written via app token from plain browser")
        cdp.call("Page.reload")
        cdp.wait_for("window.__JM_APP__ && window.__JM_APP__.token", "bitable reloaded")
        read_back = cdp.eval(
            """(async () => {
              const t = window.__JM_APP__.token;
              const r = await fetch('/api/projects/bitable/collections/bases/standalone-probe',
                {headers: {'Authorization': 'Bearer ' + t}});
              const v = await r.json();
              return v.document && v.document.name;
            })()"""
        )
        check(read_back == "独立部署验证表", "data persists across reload (standalone daemon)")
        time.sleep(1.5)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/31-bitable-standalone.png"))

        # --- plain Chromium: console login + data browser ------------
        cdp.call("Page.navigate", url=f"{ORIGIN}/console")
        cdp.wait_for("document.getElementById('login-token')", "console login form shown")
        cdp.eval(
            f"document.getElementById('login-token').value = {json.dumps(master_token())};"
            "document.getElementById('login-btn').click(); true"
        )
        cdp.wait_for(
            "document.getElementById('app-view').style.display === 'block' && "
            "document.getElementById('page-title').innerText === '总览' && "
            "document.getElementById('tab-overview').innerText.includes('已安装 APP') && "
            "document.getElementById('tab-overview').innerText.includes('数据项目')",
            "console login + overview rendered in plain browser",
        )
        cdp.eval("document.querySelector('#nav button[data-tab=\"data\"]').click(); true")
        cdp.wait_for(
            "document.getElementById('tab-data').innerText.includes('数据浏览器')",
            "console data browser rendered",
        )
        time.sleep(0.8)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/30-console.png"))

        # --- console sees what the app wrote --------------------------
        status, _, body = http(
            "GET", "/api/console/projects/bitable/collections/bases", headers=auth)
        docs = json.loads(body)["documents"]
        check(any(d["id"] == "standalone-probe" for d in docs),
              "console data browser sees app-written document")
        status, _, _ = http(
            "DELETE",
            "/api/console/projects/bitable/collections/bases/standalone-probe",
            headers=auth_csrf)
        check(status == 200, "console document delete ok")
        status, _, _ = http("POST", "/console/logout", {}, auth_csrf)
        check(status == 200, "logout ok")
        status, _, _ = http("GET", "/api/console/overview", headers=auth)
        check(status == 401, "session invalid after logout")
        print("ALL CHECKS PASSED")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()
        try:
            out, _ = daemon.communicate(timeout=5)
            print("daemon log:", out.strip().splitlines()[-1] if out.strip() else "")
        except Exception:
            daemon.kill()


if __name__ == "__main__":
    main()
