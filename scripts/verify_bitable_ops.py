#!/usr/bin/env python3
"""Verify bitable degradation cleared (night slice 22).

Daemon (single-domain) + mock WebDAV + mock SMTP + headless
Chromium, proving:
  - automation recordCreated -> createRecord ({{字段}} template)
    and email actions fire from the real UI (添加记录 click),
    execution logs land on the rules
  - scheduled rules run daemon-side via functions/automation.js
    (createRecord + updateField), no browser needed
  - inbound webhook: public fn route, per-base token enforced,
    record appended without an app token
  - WebDAV: config saved daemon-side (password never echoed,
    file 0600), test/sync PUTs a .jmbak to the mock, remote list
    sees it, pull imports it back into the local backup list
  - orphan attachments: scan lists only unreferenced files,
    cleanup deletes exactly those (referenced file survives),
    re-scan is empty
Screenshots: docs/screenshots/63-bitable-automation.png,
64-bitable-webdav.png.

Run after `cargo build -p jm-daemon` and building apps/bitable.
"""
import base64
import glob
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18793
CDP_PORT = 19225
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-bitable-ops-")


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
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def jbody(raw):
    return json.loads(raw.decode() or "{}")


def wait_for(pred, desc, timeout=25):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if pred():
            print(f"ok: {desc}")
            return
        time.sleep(0.25)
    raise AssertionError(f"FAIL: timeout waiting for {desc}")


# ---- mock WebDAV -------------------------------------------------------------
dav_files = {}   # path -> bytes
dav_auth = []    # Authorization headers seen


class Dav(BaseHTTPRequestHandler):
    def _auth_ok(self):
        dav_auth.append(self.headers.get("Authorization", ""))
        expect = "Basic " + base64.b64encode(b"davuser:davpass").decode()
        return self.headers.get("Authorization") == expect

    def do_PROPFIND(self):
        if not self._auth_ok():
            return self._send(401, b"unauthorized")
        depth = self.headers.get("Depth", "0")
        items = [self.path]
        if depth == "1":
            items += [p for p in dav_files if p.startswith(self.path.rstrip("/") + "/")]
        body = ['<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">']
        for p in items:
            size = len(dav_files.get(p, b""))
            body.append(
                f"<D:response><D:href>{p}</D:href><D:propstat><D:prop>"
                f"<D:getcontentlength>{size}</D:getcontentlength>"
                f"<D:getlastmodified>Thu, 01 Jan 2027 00:00:00 GMT</D:getlastmodified>"
                f"</D:prop></D:propstat></D:response>"
            )
        body.append("</D:multistatus>")
        self._send(207, "".join(body).encode(), "application/xml")

    def do_MKCOL(self):
        if not self._auth_ok():
            return self._send(401, b"unauthorized")
        self._send(201, b"")

    def do_PUT(self):
        if not self._auth_ok():
            return self._send(401, b"unauthorized")
        dav_files[self.path] = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self._send(201, b"")

    def do_GET(self):
        if not self._auth_ok():
            return self._send(401, b"unauthorized")
        if self.path in dav_files:
            self._send(200, dav_files[self.path], "application/octet-stream")
        else:
            self._send(404, b"not found")

    def _send(self, code, body, ctype="text/plain"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *a):
        pass


dav = ThreadingHTTPServer(("127.0.0.1", 0), Dav)
DAV_PORT = dav.server_address[1]
threading.Thread(target=dav.serve_forever, daemon=True).start()

# ---- mock SMTP ---------------------------------------------------------------
smtp_data = []


def smtp_server(sock):
    while True:
        conn, _ = sock.accept()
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


smtp_sock = socket.socket()
smtp_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
smtp_sock.bind(("127.0.0.1", 0))
smtp_sock.listen(5)
SMTP_PORT = smtp_sock.getsockname()[1]
threading.Thread(target=smtp_server, args=(smtp_sock,), daemon=True).start()


# ---- CDP ---------------------------------------------------------------------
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
            raise RuntimeError(f"eval failed: {expr[:120]} -> {result['exceptionDetails']}")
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
        with open(path, "wb") as fh:
            fh.write(base64.b64decode(shot["data"]))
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


def seed_base():
    view = {
        "id": "view1", "name": "表格视图", "type": "grid",
        "hiddenFieldIds": [], "fieldOrder": ["f_title", "f_status", "f_note"],
        "filters": [], "filterConjunction": "and", "sorts": [],
        "groupByFieldId": None, "rowHeight": "medium",
        "freezeFirstCol": True, "aggregations": {},
    }
    return {
        "id": "ops-base",
        "title": "自动化验证库",
        "isStarred": False,
        "activeTableId": "tbl1",
        "members": [{"id": "member-me", "name": "我", "role": "所有者",
                     "color": "#3370FF", "initials": "我"}],
        "tables": [{
            "id": "tbl1", "name": "订单", "icon": "table", "description": "",
            "fields": [
                {"id": "f_title", "name": "标题", "type": "text", "width": 260,
                 "isPrimary": True},
                {"id": "f_status", "name": "状态", "type": "select", "width": 140,
                 "options": [
                     {"id": "opt-doing", "label": "进行中", "color": "blue"},
                     {"id": "opt-done", "label": "已完成", "color": "emerald"},
                 ]},
                {"id": "f_note", "name": "备注", "type": "text", "width": 200},
            ],
            "records": [{
                "id": "rec1",
                "values": {"f_title": "首单", "f_status": "opt-doing"},
                "comments": [],
                "createdAt": "2027-01-01T00:00:00.000Z",
                "updatedAt": "2027-01-01T00:00:00.000Z",
            }],
            "views": [view],
            "activeViewId": "view1",
        }],
        "trash": [],
        "activityLogs": [],
        "inboundToken": "inb_test_token_123",
        "automations": [
            {"id": "rule-create", "name": "新建跟进", "enabled": True,
             "tableId": "tbl1", "trigger": "recordCreated",
             "action": "createRecord", "targetTableId": "tbl1",
             "actionValue": "跟进-{{标题}}", "runCount": 0},
            {"id": "rule-email", "name": "新单邮件", "enabled": True,
             "tableId": "tbl1", "trigger": "recordCreated",
             "action": "email", "emailTo": "ops@example.com",
             "emailSubject": "新订单通知", "runCount": 0},
            {"id": "rule-sched-create", "name": "定时建单", "enabled": True,
             "tableId": "tbl1", "trigger": "schedule",
             "scheduleFreq": "daily", "scheduleTime": "00:00",
             "action": "createRecord", "targetTableId": "tbl1",
             "actionValue": "定时记录", "runCount": 0},
            {"id": "rule-sched-update", "name": "定时归档", "enabled": True,
             "tableId": "tbl1", "trigger": "schedule",
             "scheduleFreq": "daily", "scheduleTime": "00:00",
             "action": "updateField", "actionFieldId": "f_note",
             "actionValue": "已归档", "runCount": 0},
        ],
        "updatedAt": "2027-01-01T00:00:00.000Z",
    }


def main():
    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", os.path.join(ROOT, "apps"), "--single-domain",
         "--public-url", ORIGIN],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    chrome = None
    try:
        def healthy():
            try:
                return http("GET", "/health")[0] == 200
            except Exception:
                return False
        wait_for(healthy, "daemon health")
        master = open(os.path.join(DATA_DIR, "master-token")).read().strip()
        auth = {"Authorization": f"Bearer {master}"}

        # SMTP config (daemon-side file, security none -> mock).
        with open(os.path.join(DATA_DIR, "smtp.json"), "w") as fh:
            json.dump({"host": "127.0.0.1", "port": SMTP_PORT,
                       "security": "none", "from": "base@example.com"}, fh)

        # Seed base + referenced/orphan files.
        status, _, raw = http(
            "PUT", "/api/projects/bitable/collections/bases/ops-base",
            seed_base(), auth)
        check(status == 200, f"seed base written ({status})")

        def upload(name, text):
            data = "data:text/plain;base64," + base64.b64encode(text.encode()).decode()
            s, _, r = http("POST", "/api/projects/bitable/files",
                           {"name": name, "data": data}, auth)
            assert s == 201, (s, r)
            return jbody(r)

        kept = upload("kept.txt", "referenced attachment")
        orphan1 = upload("orphan-a.txt", "orphan a")
        orphan2 = upload("orphan-b.txt", "orphan b longer content")
        # Reference kept file from a KV value (attachment URL shape).
        http("PUT", "/api/projects/bitable/kv/attachment-ref",
             {"value": kept["url"]}, auth)

        # --- orphan scan/cleanup -------------------------------------
        status, _, raw = http("POST", "/api/projects/bitable/files/orphan-scan",
                              {}, auth)
        scan = jbody(raw)
        ids = {o["id"] for o in scan["orphans"]}
        check(ids == {orphan1["id"], orphan2["id"]},
              f"orphan scan lists only unreferenced files ({ids})")
        check(scan["totalBytes"] == orphan1["size"] + orphan2["size"],
              "orphan totalBytes sums sizes")
        # Cleanup including the referenced id: daemon must refuse it.
        status, _, raw = http(
            "POST", "/api/projects/bitable/files/orphan-cleanup",
            {"ids": [orphan1["id"], orphan2["id"], kept["id"]]}, auth)
        res = jbody(raw)
        check(res["deleted"] == 2, f"cleanup deleted exactly the orphans ({res})")
        status, _, _ = http("GET", kept["url"], headers=auth)
        check(status == 200, "referenced file survives cleanup")
        status, _, raw = http("POST", "/api/projects/bitable/files/orphan-scan",
                              {}, auth)
        check(jbody(raw)["orphans"] == [], "re-scan empty after cleanup")

        # --- WebDAV config/sync/pull ---------------------------------
        status, _, raw = http("GET", "/api/projects/bitable/backups/webdav",
                              headers=auth)
        check(jbody(raw)["configured"] is False, "webdav initially unconfigured")
        status, _, raw = http(
            "PUT", "/api/projects/bitable/backups/webdav",
            {"url": f"http://127.0.0.1:{DAV_PORT}/dav",
             "username": "davuser", "password": "davpass",
             "dir": "jmspace/bitable", "interval_secs": 0}, auth)
        st = jbody(raw)
        check(status == 200 and st["configured"] and st["has_password"],
              "webdav config saved")
        check("davpass" not in raw.decode(), "password never echoed")
        mode = oct(os.stat(os.path.join(DATA_DIR, "webdav-bitable.json")).st_mode & 0o777)
        check(mode == "0o600", f"webdav config file 0600 ({mode})")
        status, _, raw = http("POST", "/api/projects/bitable/backups/webdav/test",
                              {}, auth)
        check(jbody(raw).get("ok"), f"webdav test connection ok ({status} {raw!r})")
        status, _, raw = http("POST", "/api/projects/bitable/backups/webdav/sync",
                              {}, auth)
        sync = jbody(raw)
        check(status == 200 and sync["ok"] and sync["filename"].endswith(".jmbak"),
              f"webdav sync uploaded package ({sync})")
        remote_path = f"/dav/jmspace/bitable/{sync['filename']}"
        check(remote_path in dav_files and len(dav_files[remote_path]) == sync["size"],
              "mock WebDAV holds the package bytes")
        status, _, raw = http("GET", "/api/projects/bitable/backups/webdav/remote",
                              headers=auth)
        files = jbody(raw)["files"]
        check(any(f["filename"] == sync["filename"] for f in files),
              f"remote list sees package ({files})")
        status, _, raw = http("GET", "/api/projects/bitable/backups", headers=auth)
        before = len(jbody(raw)["backups"])
        status, _, raw = http(
            "POST", "/api/projects/bitable/backups/webdav/pull",
            {"filename": sync["filename"]}, auth)
        check(jbody(raw)["ok"], f"webdav pull imported ({raw!r})")
        status, _, raw = http("GET", "/api/projects/bitable/backups", headers=auth)
        check(len(jbody(raw)["backups"]) == before + 1,
              "pulled package appears in local backup list")

        # --- inbound webhook (public fn route) -----------------------
        status, _, raw = http(
            "POST", "/api/projects/bitable/fn/inbound/ops-base",
            {"tableId": "tbl1", "values": {"f_title": "外部录入"}},
            {"x-inbound-token": "wrong"})
        check(status == 403, f"inbound wrong token refused ({status})")
        status, _, raw = http(
            "POST", "/api/projects/bitable/fn/inbound/ops-base",
            {"tableId": "tbl1", "values": {"f_title": "外部录入"}},
            {"x-inbound-token": "inb_test_token_123"})
        check(status == 201, f"inbound without app token appends ({status} {raw!r})")

        # --- scheduled automation daemon-side ------------------------
        status, _, raw = http(
            "POST", "/api/projects/bitable/jobs",
            {"name": "ops-automation-tick", "kind": "function",
             "schedule": {"interval_secs": 3600},
             "params": {"function": "automationTick", "payload": {}}}, auth)
        job = jbody(raw)
        check(status in (200, 201) and job.get("id"), f"tick job created ({status} {raw!r})")
        status, _, raw = http(
            "POST", f"/api/projects/bitable/jobs/{job['id']}/run", {}, auth)
        run = jbody(raw)
        check(run["status"] == "succeeded", f"automationTick run succeeded ({run})")

        def get_base():
            s, _, r = http("GET", "/api/projects/bitable/collections/bases/ops-base",
                           headers=auth)
            return jbody(r)["document"]

        doc = get_base()
        titles = [r["values"].get("f_title") for r in doc["tables"][0]["records"]]
        check("定时记录" in titles, f"schedule createRecord inserted ({titles})")
        check(all(r["values"].get("f_note") == "已归档"
                  for r in doc["tables"][0]["records"]),
              "schedule updateField applied to all records")
        sched_logs = [a for a in doc["automations"]
                      if a["id"].startswith("rule-sched")]
        check(all(a.get("logs") and a["logs"][0]["ok"] for a in sched_logs),
              f"schedule rules logged ok ({[a.get('lastResult') for a in sched_logs]})")
        http("DELETE", f"/api/projects/bitable/jobs/{job['id']}", headers=auth)

        # --- UI automation: 添加记录 -> createRecord + email ----------
        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}", "--window-size=1400,950",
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
        cdp.call("Page.navigate", url=f"{ORIGIN}/apps/bitable/")
        cdp.wait_for("window.__JM_APP__ && window.__JM_APP__.token",
                     "bitable page loaded with capability token")
        try:
            cdp.wait_for("document.body.innerText.includes('首单')",
                         "seeded base rendered")
        except AssertionError:
            print("BODY:", cdp.eval("document.body.innerText.slice(0, 2000)"))
            raise
        cdp.eval(
            "[...document.querySelectorAll('button')]"
            ".find(b => b.innerText.trim() === '添加记录')?.click(); true")
        # New empty record triggers createRecord (跟进-…) + email.
        wait_for(lambda: any(
            (r["values"].get("f_title") or "").startswith("跟进-")
            for r in get_base()["tables"][0]["records"]),
            "recordCreated createRecord inserted follow-up record")
        wait_for(lambda: any("ops@example.com" in line or "新订单通知" in line
                             for line in smtp_data),
                 "recordCreated email reached mock SMTP")
        doc = get_base()
        ui_logs = {a["id"]: a.get("logs") or [] for a in doc["automations"]}
        check(ui_logs["rule-create"] and ui_logs["rule-create"][0]["ok"],
              f"createRecord rule logged ({ui_logs['rule-create']})")
        check(ui_logs["rule-email"] and ui_logs["rule-email"][0]["ok"],
              f"email rule logged ({ui_logs['rule-email']})")

        # Automation modal: rules + logs visible, no degradation text.
        cdp.eval(
            "[...document.querySelectorAll('button')]"
            ".find(b => b.innerText.trim() === '自动化')?.click(); true")
        cdp.wait_for("document.body.innerText.includes('自动化工作流')",
                     "automation modal opens")
        body = cdp.eval("document.body.innerText")
        check("发送邮件" in body and "新建记录" in body,
              "modal offers email + createRecord actions")
        check("尚未提供" not in body and "未提供" not in body,
              "no degradation copy in automation modal")
        time.sleep(0.6)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/63-bitable-automation.png"))

        # Backups modal: WebDAV config form + orphan cleanup entry.
        # Close automation modal via its header X (first button in
        # the overlay header row).
        cdp.eval(
            "document.querySelector('.fixed.inset-0.z-50 button')?.click(); true")
        # The header X is the last button of the title row; click
        # by position if the modal is still open.
        if cdp.eval("document.body.innerText.includes('自动化工作流')"):
            cdp.eval(
                "[...document.querySelectorAll('.fixed.inset-0.z-50 button')]"
                ".slice(0, 3).at(-1)?.click(); true")
        time.sleep(0.5)
        cdp.eval(
            "[...document.querySelectorAll('button')]"
            ".find(b => b.innerText.trim() === '数据 / Excel')?.click(); true")
        time.sleep(0.5)
        cdp.eval(
            "[...document.querySelectorAll('button')]"
            ".find(b => b.innerText.trim() === '快照备份')?.click(); true")
        cdp.wait_for("document.body.innerText.includes('WebDAV 远端备份')",
                     "webdav config form in backups tab")
        body = cdp.eval("document.body.innerText")
        check("孤儿附件清理" in body and "扫描未引用附件" in body,
              "orphan cleanup entry present")
        check("尚未提供" not in body, "no degradation copy in backups tab")
        time.sleep(0.6)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/64-bitable-webdav.png"))

        print("\nALL BITABLE OPS CHECKS PASSED")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()
        try:
            out, _ = daemon.communicate(timeout=5)
        except Exception:
            daemon.kill()
            out = ""
        if os.environ.get("JM_VERIFY_VERBOSE"):
            print(out[-3000:])


if __name__ == "__main__":
    main()
