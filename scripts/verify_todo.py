#!/usr/bin/env python3
"""Verify todo polish (night slice 18).

Daemon-only (single-domain) + plain headless Chromium driving the
todo app UI: list grouping, subtasks + progress, weekly repeat
spawning the next round on completion, drag reorder, reminder
settings (email KV, webhook SSRF rejection, browser-notification
state), reminder job (manifest schedule synced, manual run record,
reminder document + banner, idempotent re-check), calendar month
view with due chips + click-to-set-due.
Screenshots: docs/screenshots/55-todo-polish.png,
56-todo-calendar.png. Run after `cargo build -p jm-daemon`.
"""
import base64
import datetime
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
DATA_DIR = tempfile.mkdtemp(prefix="jm-todo-data-")
TODAY = datetime.date.today()
YESTERDAY = (TODAY - datetime.timedelta(days=1)).isoformat()
NEXT_WEEK = (TODAY + datetime.timedelta(days=7)).isoformat()


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def http(method, path, headers=None, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(ORIGIN + path, method=method,
                                 headers=headers or {}, data=data)
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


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
            raise RuntimeError(f"eval failed: {expr[:120]} -> {result['exceptionDetails']}")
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
            time.sleep(0.3)
        raise AssertionError(
            f"FAIL: timeout waiting for {desc} ({expr}; last eval error: {last})")

    def screenshot(self, path):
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
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", os.path.join(ROOT, "apps"), "--single-domain",
         "--public-url", ORIGIN],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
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
        auth = {"Authorization": f"Bearer {master}",
                "Content-Type": "application/json"}

        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}", "--window-size=1400,950",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-')}", "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        targets = None
        for _ in range(50):
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{CDP_PORT}/json/list", timeout=3) as r:
                    targets = json.load(r)
                break
            except Exception:
                time.sleep(0.3)
        page = next(t for t in targets if t["type"] == "page")
        cdp = Cdp(page["webSocketDebuggerUrl"])
        cdp.call("Page.enable")
        cdp.call("Page.navigate", url=f"{ORIGIN}/apps/todo/")
        cdp.wait_for("window.__JM_APP__ && window.__JM_APP__.token", "todo got capability token")
        perms = cdp.eval("window.__JM_APP__.permissions.join(',')")
        for p in ("data.collections", "data.kv", "functions", "tasks", "webhooks", "mail.send"):
            check(p in perms, f"manifest grants {p}")
        cdp.eval("""
          window.confirm = () => true;
          window.__set = (id, v) => { const e = document.getElementById(id);
            e.value = v; e.dispatchEvent(new Event('input', {bubbles: true})); };
          window.__taskEl = (title) => [...document.querySelectorAll('#list .task')]
            .find(e => e.querySelector('.t') && e.querySelector('.t').textContent === title);
          true""")

        # --- list grouping ------------------------------------------
        cdp.eval("window.__set('new-list', '工作');"
                 " document.getElementById('add-list-form').requestSubmit(); true")
        cdp.wait_for("document.getElementById('lists').textContent.includes('工作')",
                     "list 工作 created and active")

        # --- weekly repeat task due today with reminder --------------
        cdp.eval(f"""
          window.__set('new-title', '写周报');
          window.__set('new-due', '{TODAY.isoformat()}');
          document.getElementById('new-repeat').value = 'weekly';
          document.getElementById('new-remind').checked = true;
          document.getElementById('add-form').requestSubmit(); true""")
        cdp.wait_for("window.__taskEl('写周报')", "repeat task created")
        check(cdp.eval("window.__taskEl('写周报').textContent.includes('每周重复')"),
              "repeat badge shown")

        # --- subtask --------------------------------------------------
        cdp.eval("window.__taskEl('写周报').querySelector('.add-sub').click(); true")
        cdp.wait_for("document.querySelector('.sub-title')", "subtask input opens")
        cdp.eval("document.querySelector('.sub-title').value = '收集数据';"
                 " document.querySelector('.sub-add-row').requestSubmit(); true")
        cdp.wait_for("window.__taskEl('收集数据')", "subtask created")
        check(cdp.eval("window.__taskEl('写周报').textContent.includes('子任务 0/1')"),
              "subtask progress 0/1")
        cdp.eval("window.__taskEl('收集数据').querySelector('.toggle').click(); true")
        cdp.wait_for("window.__taskEl('写周报').textContent.includes('子任务 1/1')",
                     "subtask progress 1/1")

        # --- completing repeat spawns next round ----------------------
        cdp.eval("window.__taskEl('写周报').querySelector('.toggle').click(); true")
        cdp.wait_for(
            f"[...document.querySelectorAll('#list .task')].filter(e =>"
            f" e.querySelector('.t').textContent === '写周报').length === 2",
            "next round spawned")
        check(cdp.eval(
            f"[...document.querySelectorAll('#list .task')].some(e =>"
            f" e.textContent.includes('{NEXT_WEEK}'))"),
            f"next round due {NEXT_WEEK}")
        check(cdp.eval("document.getElementById('reminder-banner').textContent.includes('已生成下期')"),
              "spawn banner shown")

        # --- drag reorder ---------------------------------------------
        cdp.eval("document.querySelector('[data-list=\"\"]').click(); true")
        for title in ("任务甲", "任务乙"):
            cdp.eval(f"window.__set('new-title', '{title}');"
                     " document.getElementById('add-form').requestSubmit(); true")
            cdp.wait_for(f"window.__taskEl('{title}')", f"{title} created")
        cdp.eval("""
          (() => {
            const a = window.__taskEl('任务甲'), b = window.__taskEl('任务乙');
            const dt = new DataTransfer();
            b.dispatchEvent(new DragEvent('dragstart', {bubbles: true, dataTransfer: dt}));
            a.dispatchEvent(new DragEvent('dragover', {bubbles: true, cancelable: true, dataTransfer: dt}));
            a.dispatchEvent(new DragEvent('drop', {bubbles: true, cancelable: true, dataTransfer: dt}));
            b.dispatchEvent(new DragEvent('dragend', {bubbles: true, dataTransfer: dt}));
            return true; })()""")
        cdp.wait_for("""
          (() => { const titles = [...document.querySelectorAll('#list .task:not(.subtask) .t')]
            .map(e => e.textContent);
            return titles.indexOf('任务乙') >= 0 &&
                   titles.indexOf('任务乙') < titles.indexOf('任务甲'); })()""",
            "drag reorder 乙 before 甲")
        # order persists after reload
        cdp.call("Page.reload")
        cdp.wait_for("[...document.querySelectorAll('#list .task .t')]"
                     ".some(e => e.textContent === '任务乙')", "reload keeps tasks")
        cdp.eval("""
          window.confirm = () => true;
          window.__set = (id, v) => { const e = document.getElementById(id);
            e.value = v; e.dispatchEvent(new Event('input', {bubbles: true})); };
          window.__taskEl = (title) => [...document.querySelectorAll('#list .task')]
            .find(e => e.querySelector('.t') && e.querySelector('.t').textContent === title);
          true""")
        check(cdp.eval("""
          (() => { const titles = [...document.querySelectorAll('#list .task:not(.subtask) .t')]
            .map(e => e.textContent);
            return titles.indexOf('任务乙') < titles.indexOf('任务甲'); })()"""),
            "drag order persisted")

        # --- overdue reminder task + settings --------------------------
        cdp.eval(f"""
          window.__set('new-title', '逾期提醒任务');
          window.__set('new-due', '{YESTERDAY}');
          document.getElementById('new-remind').checked = true;
          document.getElementById('add-form').requestSubmit(); true""")
        cdp.wait_for("window.__taskEl('逾期提醒任务')", "overdue remind task created")
        cdp.eval("document.getElementById('settings-btn').click(); true")
        cdp.wait_for("document.getElementById('settings-panel').style.display === 'block'",
                     "reminder settings open")
        check(cdp.eval("document.getElementById('notify-state').textContent.length > 0"),
              "browser notification state shown")
        cdp.eval("window.__set('reminder-email', 'me@example.com');"
                 " document.getElementById('save-email-btn').click(); true")
        cdp.wait_for("document.getElementById('email-state').textContent.includes('已保存')",
                     "reminder email saved")
        status, body = http("GET", "/api/projects/todo/kv/settings", auth)
        check(status == 200 and json.loads(body)["value"]["reminder_email"] == "me@example.com",
              "reminder email in KV")
        # webhook to a private address must be refused (SSRF guard)
        cdp.eval("window.__set('webhook-url', 'http://127.0.0.1:9999/hook');"
                 " document.getElementById('save-webhook-btn').click(); true")
        cdp.wait_for("document.getElementById('banner').textContent.includes('403') ||"
                     " document.getElementById('banner').textContent.includes('400')",
                     "private webhook URL rejected with explicit error")

        # --- reminder job: manifest schedule + manual run -------------
        status, body = http("GET", "/api/projects/todo/jobs", auth)
        jobs = json.loads(body).get("jobs", [])
        job = next((j for j in jobs if j.get("name") == "reminder-check"), None)
        check(job is not None, f"manifest reminder-check job synced ({[j.get('name') for j in jobs]})")
        status, body = http("POST", f"/api/projects/todo/jobs/{job['id']}/run", auth, {})
        check(status in (200, 201), f"manual job run accepted ({status})")
        status, body = http("GET", f"/api/projects/todo/jobs/{job['id']}/runs", auth)
        runs = json.loads(body).get("runs", [])
        check(runs and runs[0].get("status") == "succeeded",
              f"job run record succeeded ({runs[0].get('status') if runs else 'none'})")
        status, body = http("GET", "/api/projects/todo/collections/reminders", auth)
        rems = json.loads(body).get("documents", [])
        check(any(r.get("title") == "逾期提醒任务" for r in rems),
              "reminder document written by job")
        check(not any(r.get("title") == "写周报" for r in rems),
              "completed repeat round not reminded (next due next week)")

        # banner + idempotent re-check via UI
        cdp.eval("document.getElementById('check-now-btn').click(); true")
        cdp.wait_for("document.getElementById('check-state').textContent.includes('新生成 0')",
                     "re-check idempotent (0 new)")
        cdp.wait_for("document.getElementById('reminder-banner').textContent.includes('到期提醒')",
                     "reminder banner shown in app")
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/55-todo-polish.png"))
        cdp.eval("document.getElementById('rem-read').click(); true")
        cdp.wait_for("document.getElementById('reminder-banner').style.display === 'none'",
                     "mark read hides banner")

        # --- calendar ---------------------------------------------------
        cdp.eval("document.getElementById('view-cal').click(); true")
        cdp.wait_for("document.querySelectorAll('.cal-cell').length === 42",
                     "calendar month grid 42 cells")
        check(cdp.eval("document.querySelectorAll('.cal-chip').length >= 2"),
              "due chips rendered")
        check(cdp.eval("document.querySelector('.cal-cell.today') !== null"),
              "today cell highlighted")
        target = (TODAY + datetime.timedelta(days=3)).isoformat()
        cdp.eval(f"document.querySelector('[data-date=\"{target}\"]').click(); true")
        check(cdp.eval("document.getElementById('new-due').value") == target,
              "clicking a day fills due date")
        cdp.eval("document.getElementById('cal-card').scrollIntoView(); true")
        time.sleep(0.4)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/56-todo-calendar.png"))

        print("ALL PASS")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()


if __name__ == "__main__":
    main()
