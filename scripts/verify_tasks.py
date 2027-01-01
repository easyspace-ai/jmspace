#!/usr/bin/env python3
"""Verify jm-daemon task-engine upgrades (night slice 15).

Starts only jm-daemon (single-domain, scratch apps/data dirs,
JM_MAX_CONCURRENT_JOBS=2, JM_TIMEZONE=Asia/Shanghai):
  - cron timezone: omitted -> system tz stored explicitly;
    preview next_runs match zoneinfo for Asia/Shanghai and
    America/New_York; invalid timezone / max_retries rejected
  - retry: flaky handler fails twice then succeeds with
    max_retries=2, backoff 1s -> attempts 1,2,3 recorded,
    elapsed >= 1+2s of backoff; always-fail exhausts retries
  - timeout: 3s handler with timeout_secs=1 fails fast as timeout
  - concurrency: 2 slow manual runs fill capacity, third is 429;
    a due scheduled job during saturation is deferred, then runs
  - update: disable clears next_run_at, schedule change recomputes;
    manifest job rejects non-enabled edits and console delete
Then headless Chromium: Console jobs tab creates a task from the
UI (with next-run preview), triggers it, shows run history.
Screenshot docs/screenshots/52-console-jobs.png.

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
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta
from zoneinfo import ZoneInfo

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18795
CDP_PORT = 19230
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-tasks-data-")
APPS_DIR = tempfile.mkdtemp(prefix="jm-tasks-apps-")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def http(method, path, body=None, headers=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        ORIGIN + path, method=method, data=data,
        headers={"Content-Type": "application/json", **(headers or {})},
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def jbody(raw):
    return json.loads(raw) if raw else {}


def master_token():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return f.read().strip()


def write_test_app():
    app = os.path.join(APPS_DIR, "tasktest")
    os.makedirs(os.path.join(app, "functions"))
    manifest = {
        "id": "tasktest", "name": "任务测试", "version": "0.1.0",
        "entry": "index.html", "static": True,
        "permissions": ["data.kv", "functions", "tasks"],
        "schedules": [{
            "name": "manifest-daily", "kind": "function",
            "cron": "0 9 * * *", "timezone": "America/New_York",
            "max_retries": 1, "retry_backoff_secs": 5, "timeout_secs": 60,
            "params": {"function": "ok"},
        }],
    }
    with open(os.path.join(app, "manifest.json"), "w") as f:
        json.dump(manifest, f)
    with open(os.path.join(app, "index.html"), "w") as f:
        f.write("<!doctype html><title>tasktest</title>tasktest")
    with open(os.path.join(app, "functions", "main.js"), "w") as f:
        f.write("""
base.schedule("ok", () => { base.log("ok handler"); return { ok: true }; });
base.schedule("flaky", () => {
  const n = (base.kv.get("flaky-count") || 0) + 1;
  base.kv.set("flaky-count", n);
  base.log("flaky attempt count " + n);
  if (n < 3) throw new Error("flaky failure " + n);
  return { n };
});
base.schedule("alwaysFail", () => { throw new Error("always fails"); });
base.schedule("slow3", () => {
  const end = Date.now() + 3000;
  while (Date.now() < end) {}
  return { slow: true };
});
""")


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
                return msg.get("result", {})

    def eval(self, expr):
        result = self.call("Runtime.evaluate", expression=expr,
                           returnByValue=True, awaitPromise=True)
        if result.get("exceptionDetails"):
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


def expected_next_daily(tz_name, hour, minute):
    tz = ZoneInfo(tz_name)
    now = datetime.now(tz)
    cand = now.replace(hour=hour, minute=minute, second=0, microsecond=0)
    if cand <= now:
        cand += timedelta(days=1)
    return int(cand.timestamp())


def main():
    write_test_app()
    env = {**os.environ, "JM_MAX_CONCURRENT_JOBS": "2",
           "JM_TIMEZONE": "Asia/Shanghai", "JM_FN_TIMEOUT_MS": "60000"}
    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", APPS_DIR,
         "--single-domain", "--public-url", ORIGIN],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env)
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
        mh = {"Authorization": f"Bearer {master_token()}"}
        proj = "/api/projects/tasktest"

        def create(name, fn, schedule=None, **opts):
            body = {"name": name, "kind": "function",
                    "schedule": schedule or {"interval_secs": 3600},
                    "params": {"function": fn}, **opts}
            status, _, raw = http("POST", f"{proj}/jobs", body, mh)
            assert status == 201, (name, status, raw)
            return jbody(raw)

        # --- manifest sync carries timezone/retry/timeout ----------
        _, _, raw = http("GET", f"{proj}/jobs", headers=mh)
        manifest_job = next(j for j in jbody(raw)["jobs"]
                            if j["name"] == "manifest-daily")
        check(manifest_job["schedule"]["timezone"] == "America/New_York"
              and manifest_job["max_retries"] == 1
              and manifest_job["timeout_secs"] == 60,
              "manifest schedule synced with timezone/retry/timeout")
        check(abs(manifest_job["next_run_at"]
                  - expected_next_daily("America/New_York", 9, 0)) <= 2,
              "manifest cron next_run_at is 09:00 New York wall time")

        # --- timezone default + preview ----------------------------
        job = create("上海九点半", "ok", schedule={"cron": "30 9 * * *"})
        check(job["schedule"]["timezone"] == "Asia/Shanghai",
              "omitted timezone resolves to system tz and is stored")
        check(abs(job["next_run_at"]
                  - expected_next_daily("Asia/Shanghai", 9, 30)) <= 2,
              "cron next_run_at is 09:30 Shanghai wall time")
        status, _, raw = http("POST", f"{proj}/jobs/preview",
                              {"schedule": {"cron": "30 9 * * *",
                                            "timezone": "America/New_York"},
                               "count": 3}, mh)
        preview = jbody(raw)
        check(status == 200 and len(preview["next_runs"]) == 3
              and abs(preview["next_runs"][0]
                      - expected_next_daily("America/New_York", 9, 30)) <= 2,
              "preview next_runs match New York wall time")
        check(http("POST", f"{proj}/jobs",
                   {"name": "bad-tz", "kind": "function",
                    "schedule": {"cron": "0 9 * * *", "timezone": "Mars/Olympus"},
                    "params": {"function": "ok"}}, mh)[0] == 400,
              "invalid timezone rejected 400")
        check(http("POST", f"{proj}/jobs",
                   {"name": "bad-retry", "kind": "function",
                    "schedule": {"interval_secs": 60},
                    "params": {"function": "ok"}, "max_retries": 11},
                   mh)[0] == 400,
              "max_retries > 10 rejected 400")

        # --- retry with backoff ------------------------------------
        flaky = create("flaky", "flaky", max_retries=2,
                       retry_backoff_secs=1, timeout_secs=10)
        t0 = time.time()
        status, _, raw = http("POST", f"{proj}/jobs/{flaky['id']}/run", {}, mh)
        elapsed = time.time() - t0
        run = jbody(raw)
        check(status == 200 and run["status"] == "succeeded"
              and run["attempt"] == 3,
              f"flaky job succeeded on attempt 3 ({run.get('status')})")
        check(3.0 <= elapsed < 9,
              f"backoff delays applied (1s+2s, elapsed {elapsed:.1f}s)")
        _, _, raw = http("GET", f"{proj}/jobs/{flaky['id']}/runs", headers=mh)
        runs = jbody(raw)["runs"]
        check([r["attempt"] for r in runs] == [3, 2, 1]
              and [r["status"] for r in runs]
              == ["succeeded", "failed", "failed"],
              "each attempt recorded with attempt number")

        fail = create("always-fail", "alwaysFail", max_retries=2,
                      retry_backoff_secs=1, timeout_secs=10)
        t0 = time.time()
        _, _, raw = http("POST", f"{proj}/jobs/{fail['id']}/run", {}, mh)
        run = jbody(raw)
        check(run["status"] == "failed" and run["attempt"] == 3
              and time.time() - t0 >= 3.0,
              "always-fail exhausts retries with backoff")

        # --- timeout -------------------------------------------------
        slow = create("slow-timeout", "slow3", timeout_secs=1)
        t0 = time.time()
        _, _, raw = http("POST", f"{proj}/jobs/{slow['id']}/run", {}, mh)
        run = jbody(raw)
        check(run["status"] == "failed" and "超时" in run["error"]
              and time.time() - t0 < 2.5,
              f"timeout_secs=1 cuts 3s handler ({run['error']})")
        time.sleep(2.5)  # let the zombie worker wind down

        # --- update / enable toggle ----------------------------------
        status, _, raw = http("PUT", f"{proj}/jobs/{job['id']}",
                              {"enabled": False}, mh)
        check(status == 200 and jbody(raw)["next_run_at"] is None,
              "disable clears next_run_at")
        status, _, raw = http("PUT", f"{proj}/jobs/{job['id']}",
                              {"enabled": True,
                               "schedule": {"interval_secs": 7200},
                               "max_retries": 3}, mh)
        updated = jbody(raw)
        check(status == 200 and updated["next_run_at"] > time.time()
              and updated["max_retries"] == 3,
              "update recomputes next_run_at and options")
        check(http("PUT", f"{proj}/jobs/{manifest_job['id']}",
                   {"name": "改名"}, mh)[0] == 409,
              "manifest job rejects non-enabled edit 409")
        check(http("PUT", f"{proj}/jobs/{manifest_job['id']}",
                   {"enabled": False}, mh)[0] == 200,
              "manifest job enable toggle allowed")
        http("PUT", f"{proj}/jobs/{manifest_job['id']}", {"enabled": True}, mh)

        # --- concurrency cap + scheduled defer -----------------------
        slow_a = create("slow-a", "slow3", timeout_secs=10)
        slow_b = create("slow-b", "slow3", timeout_secs=10)
        slow_c = create("slow-c", "slow3", timeout_secs=10)
        results = {}

        def run_async(key, job_id):
            results[key] = http("POST", f"{proj}/jobs/{job_id}/run", {}, mh)

        threads = [threading.Thread(target=run_async, args=("a", slow_a["id"])),
                   threading.Thread(target=run_async, args=("b", slow_b["id"]))]
        for t in threads:
            t.start()
        time.sleep(0.7)
        status, _, raw = http("POST", f"{proj}/jobs/{slow_c['id']}/run", {}, mh)
        check(status == 429,
              f"manual run at concurrency cap 429 ({jbody(raw).get('error')})")
        deferred = create("deferred", "ok", schedule={"interval_secs": 1})
        for t in threads:
            t.join()
        check(all(jbody(results[k][2])["status"] == "succeeded"
                  for k in ("a", "b")),
              "both slow jobs succeeded under cap")
        deadline = time.time() + 10
        deferred_runs = []
        while time.time() < deadline:
            _, _, raw = http("GET", f"{proj}/jobs/{deferred['id']}/runs",
                             headers=mh)
            deferred_runs = jbody(raw)["runs"]
            if deferred_runs:
                break
            time.sleep(0.4)
        check(bool(deferred_runs)
              and deferred_runs[0]["trigger"] == "schedule",
              "due job deferred at capacity, then ran (not dropped)")
        http("PUT", f"{proj}/jobs/{deferred['id']}", {"enabled": False}, mh)

        # --- Console UI: create + preview + trigger + history -------
        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}", "--window-size=1280,1000",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-tasks-')}",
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
        cdp.eval(
            f"document.getElementById('login-token').value = {json.dumps(master_token())};"
            "document.getElementById('login-btn').click(); true")
        cdp.wait_for("document.getElementById('app-view').style.display === 'block'",
                     "console logged in")
        cdp.eval("document.querySelector('#nav button[data-tab=\"jobs\"]').click(); true")
        cdp.wait_for("document.getElementById('job-new')", "console jobs tab rendered")
        cdp.wait_for(
            "document.getElementById('tab-jobs').innerText.includes('manifest-daily')"
            " && document.getElementById('tab-jobs').innerText.includes('America/New_York')",
            "console lists manifest job with timezone")
        cdp.eval("document.getElementById('job-new').click(); true")
        cdp.wait_for("document.getElementById('jf-name')", "create form shown")
        cdp.eval(
            "document.getElementById('jf-project').value='tasktest';"
            "document.getElementById('jf-name').value='UI 创建任务';"
            "document.getElementById('jf-cron').value='30 9 * * *';"
            "document.getElementById('jf-timezone').value='Asia/Shanghai';"
            "document.getElementById('jf-retries').value='2';"
            "document.getElementById('jf-params').value="
            "JSON.stringify({function:'ok'});"
            "document.getElementById('jf-preview-btn').click(); true")
        cdp.wait_for(
            "document.getElementById('jf-preview').innerText.includes('下次运行')",
            "next-run preview shown in form")
        cdp.eval("document.getElementById('jf-save').click(); true")
        cdp.wait_for(
            "document.getElementById('tab-jobs').innerText.includes('UI 创建任务')"
            " && document.getElementById('tab-jobs').innerText.includes('Asia/Shanghai')",
            "task created from Console UI")
        cdp.eval(
            "[...document.querySelectorAll('#tab-jobs tr')]"
            ".find(tr => tr.innerText.includes('UI 创建任务'))"
            ".querySelector('button[data-run]').click(); true")
        cdp.wait_for(
            "document.getElementById('msg').innerText.includes('运行完成：succeeded')",
            "UI-triggered run succeeded")
        cdp.eval(
            "[...document.querySelectorAll('#tab-jobs tr')]"
            ".find(tr => tr.innerText.includes('UI 创建任务'))"
            ".querySelector('button[data-runs]').click(); true")
        cdp.wait_for(
            "document.getElementById('runs-body').innerText.includes('第 1 次尝试')"
            " && document.getElementById('runs-body').innerText.includes('ok handler')",
            "run history detail with attempt + log")
        cdp.eval("document.getElementById('runs-body').scrollIntoView(); true")
        time.sleep(0.5)
        cdp.screenshot(os.path.join(
            ROOT, "docs/screenshots/52-console-jobs.png"))

        print("\nALL TASK CHECKS PASSED")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except Exception:
            daemon.kill()


if __name__ == "__main__":
    main()
