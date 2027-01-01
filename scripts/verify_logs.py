#!/usr/bin/env python3
"""Verify the unified observability log (logs.rs).

Starts only jm-daemon (single-domain, scratch dirs, small
JM_LOG_MAX_ROWS so ring retention is observable), generates one
event of each kind — HTTP request, function base.log, task run,
MCP audit, end-user auth (register/login fail+ok/logout),
console login fail+ok, backup create — then asserts:
  - each event is queryable via GET /api/logs (master) with
    level/source/project/keyword/time filters + pagination
  - no credential material in any log row: master token, wrong
    console token, user password, ?token= query secret
  - unauthenticated and app-token callers cannot read logs
  - ring retention prunes to the configured cap under a flood
  - Console log page renders in headless Chromium (screenshot
    docs/screenshots/32-console-logs.png), filter + detail expand

Run after `cargo build -p jm-daemon`.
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
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18789
CDP_PORT = 19224
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-logs-data-")
APPS_DIR = tempfile.mkdtemp(prefix="jm-logs-apps-")
MAX_ROWS = 300

SECRET_PASSWORD = "Sup3rSecretPassword!42"
WRONG_CONSOLE_TOKEN = "jm_master_wrongsecretvalue"
QUERY_SECRET = "querysecretvalue123"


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


def master():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return {"Authorization": "Bearer " + f.read().strip()}


def logs(params=""):
    status, _, body = http("GET", "/api/logs?limit=500" + params, headers=master())
    assert status == 200, (status, body)
    return json.loads(body)


def wait_logs(params, pred, desc, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        r = logs(params)
        if pred(r):
            print(f"ok: {desc}")
            return r
        time.sleep(0.3)
    raise AssertionError(f"FAIL: timeout {desc}; last={logs(params)}")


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


def make_logapp():
    app = os.path.join(APPS_DIR, "logapp")
    os.makedirs(os.path.join(app, "functions"))
    with open(os.path.join(app, "manifest.json"), "w") as f:
        json.dump({
            "id": "logapp", "name": "日志测试", "version": "0.1.0",
            "entry": "index.html", "static": True,
            "permissions": ["data.kv", "functions", "tasks"],
        }, f)
    with open(os.path.join(app, "index.html"), "w") as f:
        f.write("<!doctype html><title>logapp</title>logapp")
    with open(os.path.join(app, "functions", "main.js"), "w") as f:
        f.write(
            'base.route("GET", "/ping", function (req) {\n'
            '  base.log("函数日志探针 ping", { n: 42 });\n'
            '  return { ok: true };\n'
            '});\n'
            'base.schedule("probe", function () {\n'
            '  base.log("定时任务探针运行");\n'
            '  return { done: true };\n'
            '});\n'
        )


def main():
    make_logapp()
    env = {**os.environ, "JM_LOG_MAX_ROWS": str(MAX_ROWS)}
    daemon = subprocess.Popen(
        [
            os.path.join(ROOT, "target/debug/jm-daemon"),
            "--addr", f"127.0.0.1:{PORT}",
            "--data-dir", DATA_DIR,
            "--apps-dir", APPS_DIR,
            "--single-domain",
            "--public-url", ORIGIN,
        ],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env,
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
        m = master()
        master_secret = m["Authorization"].split(" ", 1)[1]

        # --- generate one event of each kind -------------------------
        status, _, _ = http("POST", "/console/login", {"token": WRONG_CONSOLE_TOKEN})
        check(status == 401, "console login with wrong token rejected")
        status, headers, body = http("POST", "/console/login", {"token": master_secret})
        check(status == 200, "console login ok")
        cookie = headers.get("set-cookie", "").split(";")[0]

        status, _, _ = http("PUT", "/api/projects/demo/kv/probe",
                            {"value": "hello"}, m)
        check(status == 200, "kv write (http event)")
        # Query-string secret must never reach the log.
        http("GET", f"/api/projects/demo/files/nope?token={QUERY_SECRET}")

        status, _, body = http(
            "POST", "/api/projects/demo/auth/register",
            {"email": "alice@example.com", "password": SECRET_PASSWORD}, m)
        check(status == 201, f"user register ({status})")
        status, _, _ = http(
            "POST", "/api/projects/demo/auth/login",
            {"email": "alice@example.com", "password": "wrong-" + SECRET_PASSWORD}, m)
        check(status == 401, "user login wrong password rejected")
        status, _, body = http(
            "POST", "/api/projects/demo/auth/login",
            {"email": "alice@example.com", "password": SECRET_PASSWORD}, m)
        check(status == 200, "user login ok")
        session = json.loads(body).get("session_token") or \
            json.loads(body).get("token") or ""
        http("POST", "/api/projects/demo/auth/logout", {},
             {**m, "X-JM-User-Session": session})

        # Function base.log via app token from the hosted index page.
        status, _, body = http("GET", "/apps/logapp/")
        tok = re.search(rb'__JM_APP__=\{[^}]*token:"([^"]+)"', body)
        check(status == 200 and tok, "logapp index injects capability token")
        app_auth = {"Authorization": "Bearer " + tok.group(1).decode()}
        status, _, _ = http("GET", "/api/projects/logapp/fn/ping", headers=app_auth)
        check(status == 200, "function route ping ok")

        # Task run (function job) via master.
        status, _, body = http(
            "POST", "/api/projects/logapp/jobs",
            {"name": "探针任务", "kind": "function",
             "params": {"function": "probe"},
             "schedule": {"interval_secs": 3600}}, m)
        check(status in (200, 201), f"job created ({status}: {body[:200]})")
        job_id = json.loads(body)["id"]
        status, _, body = http(
            "POST", f"/api/projects/logapp/jobs/{job_id}/run", {}, m)
        check(status == 200 and json.loads(body)["status"] == "succeeded",
              "job run succeeded")

        # MCP audit event.
        http("POST", "/api/mcp/config", {"enabled": True}, m)
        status, _, body = http("POST", "/api/mcp/call",
                               {"tool": "list_apps", "args": {}}, m)
        check(status == 200, f"mcp list_apps ({status})")

        # Backup event.
        status, _, body = http("POST", "/api/backups/demo", {"label": "日志验证"}, m)
        check(status == 201, f"backup created ({status})")

        # --- query + filters ------------------------------------------
        wait_logs("&source=function&q=" + urllib.parse.quote("函数日志探针"),
                  lambda r: r["total"] >= 1, "function base.log in unified log")
        r = wait_logs("&source=task&project=logapp",
                      lambda r: any("运行成功" in l["message"] for l in r["logs"]),
                      "task run outcome logged")
        check(all(l["project"] == "logapp" for l in r["logs"]),
              "project filter exact")
        r = logs("&source=auth&project=demo")
        msgs = [l["message"] for l in r["logs"]]
        for want in ("用户注册成功", "用户登录失败", "用户登录成功", "用户退出登录"):
            check(any(want in x for x in msgs), f"auth event logged: {want}")
        fail_row = next(l for l in r["logs"] if "登录失败" in l["message"])
        check(fail_row["level"] == "warn", "login failure is warn level")
        r = logs("&source=console")
        check(any("登录失败" in l["message"] for l in r["logs"])
              and any("登录成功" in l["message"] for l in r["logs"]),
              "console login fail+ok logged")
        r = logs("&source=mcp")
        check(any("list_apps" in l["message"] for l in r["logs"]),
              "mcp audit mirrored to unified log")
        # Log writes are async (batched writer thread): wait like
        # the function/task checks above instead of reading once.
        r = wait_logs(
            "&source=backup&project=demo",
            lambda r: any("备份快照已创建" in l["message"] for l in r["logs"]),
            "backup create logged")
        r = logs("&source=http&project=demo&q=" + urllib.parse.quote("/kv/probe"))
        check(r["total"] >= 1 and r["logs"][0]["meta"]["status"] == 200
              and "duration_ms" in r["logs"][0]["meta"],
              "http request logged with status+duration")
        r = logs("&level=warn")
        check(r["total"] >= 1 and all(l["level"] == "warn" for l in r["logs"]),
              "level filter exact")
        now_ms = int(time.time() * 1000)
        r = logs(f"&from={now_ms - 3600_000}&to={now_ms + 60_000}")
        check(r["total"] >= 10, "time range filter includes recent")
        r = logs(f"&to={now_ms - 3600_000}")
        check(r["total"] == 0, "time range filter excludes old")
        status, _, _ = http("GET", "/api/logs?level=bogus", headers=m)
        check(status == 400, "invalid level rejected 400")
        page1 = logs("&limit=5&offset=0")
        page2 = logs("&limit=5&offset=5")
        check(len(page1["logs"]) == 5 and page1["total"] > 5
              and page1["logs"][0]["id"] > page2["logs"][0]["id"],
              "pagination newest-first")
        check(page1["max_rows"] == MAX_ROWS, "max_rows reported from env")

        # --- sensitive material never logged ---------------------------
        everything = json.dumps(logs()["logs"], ensure_ascii=False)
        for secret, name in [
            (master_secret, "master token"),
            (WRONG_CONSOLE_TOKEN, "wrong console token"),
            (SECRET_PASSWORD, "user password"),
            (QUERY_SECRET, "?token= query secret"),
            (tok.group(1).decode(), "app capability token"),
        ]:
            check(secret not in everything, f"{name} absent from logs")

        # --- management-only surface -----------------------------------
        status, _, _ = http("GET", "/api/logs")
        check(status == 401, "unauthenticated /api/logs rejected 401")
        status, _, _ = http("GET", "/api/logs", headers=app_auth)
        check(status in (401, 403), "app token cannot read logs")
        status, _, _ = http("GET", "/api/console/logs")
        check(status == 401, "unauthenticated console logs rejected 401")
        status, _, body = http("GET", "/api/console/logs?limit=5",
                               headers={"Cookie": cookie})
        check(status == 200 and json.loads(body)["logs"],
              f"console session reads logs ({status}: {body[:160]})")

        # --- ring retention under flood --------------------------------
        for i in range(1200):
            http("GET", f"/api/projects/demo/kv/flood{i}", headers=m)
        r = wait_logs("", lambda r: r["total"] <= MAX_ROWS + 256,
                      "ring retention prunes toward cap", timeout=15)
        check(r["total"] <= MAX_ROWS + 256,
              f"retained rows {r['total']} <= cap {MAX_ROWS} + one batch")

        # --- console log page in a plain browser -----------------------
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
                ) as resp:
                    targets = json.load(resp)
                break
            except Exception:
                time.sleep(0.3)
        page = next(t for t in targets if t["type"] == "page")
        cdp = Cdp(page["webSocketDebuggerUrl"])
        cdp.call("Page.enable")
        cdp.call("Page.navigate", url=f"{ORIGIN}/console")
        cdp.wait_for("document.getElementById('login-token')", "console login shown")
        cdp.eval(
            f"document.getElementById('login-token').value = {json.dumps(master_secret)};"
            "document.getElementById('login-btn').click(); true"
        )
        cdp.wait_for(
            "document.getElementById('app-view').style.display === 'block'",
            "console entered")
        cdp.eval("document.querySelector('#nav button[data-tab=\"logs\"]').click(); true")
        cdp.wait_for(
            "document.querySelectorAll('#log-list tr.log-row').length > 0",
            "log rows rendered")
        cdp.eval(
            "document.getElementById('log-source').value = 'auth';"
            "document.getElementById('log-source').dispatchEvent(new Event('change')); true"
        )
        # Auth rows may have been pruned by the flood; filter to http
        # (flood rows) to prove filtering + detail expand instead.
        time.sleep(1.0)
        cdp.eval(
            "document.getElementById('log-source').value = 'http';"
            "document.getElementById('log-source').dispatchEvent(new Event('change')); true"
        )
        cdp.wait_for(
            "document.querySelectorAll('#log-list tr.log-row').length > 0 && "
            "document.getElementById('log-list').innerText.includes('HTTP 请求')",
            "source filter applied")
        cdp.eval("document.querySelector('#log-list tr.log-row').click(); true")
        cdp.wait_for(
            "document.querySelector('.log-detail').style.display !== 'none' && "
            "document.querySelector('.log-detail').innerText.includes('duration_ms')",
            "detail expand shows meta")
        time.sleep(0.6)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/32-console-logs.png"))
        print("ALL LOG CHECKS PASSED")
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
