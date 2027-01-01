#!/usr/bin/env python3
"""Verify jm-daemon project backups (.jmbak snapshot packages).

Starts only jm-daemon (single-domain) on a scratch port/data dir:
  - seed KV + document + attachment file, snapshot via master API
  - mutate/delete everything, restore, data reads back identical
    (incl. attachment bytes); pre-restore safety snapshot exists
  - permission matrix: no token 401, app without data.backup 403,
    bitable app token (declares data.backup) works on own project,
    cross-project 403
  - export download -> import round-trip; tampered package import
    rejected 422; corrupt package restore rejected, live data intact
  - scheduled backup fires on interval and rotation keeps N
    (manual snapshots are never rotated away)
Then headless Chromium: Console backups tab lists snapshots and
creates one from the UI. Screenshot docs/screenshots/35-console-backups.png.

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
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18791
CDP_PORT = 19226
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-backup-data-")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def http(method, path, body=None, headers=None, raw=None):
    data = raw if raw is not None else (
        json.dumps(body).encode() if body is not None else None)
    req = urllib.request.Request(
        ORIGIN + path, method=method, data=data,
        headers={"Content-Type": "application/json", **(headers or {})},
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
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

        mh = {"Authorization": f"Bearer {master_token()}"}
        bh = {"Authorization": f"Bearer {app_token('bitable')}"}
        nh = {"Authorization": f"Bearer {app_token('notes')}"}
        proj = "/api/projects/bitable"

        # --- seed data -------------------------------------------------
        http("PUT", f"{proj}/kv/probe", {"value": {"n": 42}}, mh)
        http("PUT", f"{proj}/collections/bases/base-1",
             {"id": "base-1", "title": "备份测试表"}, mh)
        payload = base64.b64encode("附件内容-hello".encode()).decode()
        status, _, body = http("POST", f"{proj}/files",
                               {"name": "note.txt",
                                "data": f"data:text/plain;base64,{payload}"}, mh)
        file_id = jbody(body)["id"]
        check(status == 201, "seed kv/doc/file written")

        # --- permission matrix -----------------------------------------
        check(http("GET", "/api/backups/bitable")[0] == 401,
              "master backup API without token 401")
        check(http("GET", f"{proj}/backups", headers=nh)[0] == 403,
              "notes token (no data.backup / wrong project) 403")
        check(http("GET", "/api/projects/notes/backups", headers=bh)[0] == 403,
              "bitable token cross-project backups 403")

        # --- snapshot via bitable app token (data.backup) ---------------
        status, _, body = http("POST", f"{proj}/backups",
                               {"label": "验证快照"}, bh)
        snap = jbody(body)
        check(status == 201 and snap["file_count"] == 1 and snap["size"] > 0,
              f"snapshot created via app token ({snap.get('filename')})")
        snap_id = snap["id"]

        # --- mutate + delete, then restore ------------------------------
        http("PUT", f"{proj}/kv/probe", {"value": {"n": 999}}, mh)
        http("DELETE", f"{proj}/collections/bases/base-1", headers=mh)
        os.remove(os.path.join(DATA_DIR, "projects", "bitable-files", file_id))
        status, _, body = http(
            "POST", f"/api/backups/bitable/{snap_id}/restore", {}, mh)
        restored = jbody(body)
        check(status == 200 and restored.get("pre_restore_backup"),
              "restore ok, pre-restore safety snapshot taken")
        _, _, body = http("GET", f"{proj}/kv/probe", headers=mh)
        check(jbody(body)["value"] == {"n": 42}, "kv restored to snapshot value")
        _, _, body = http("GET", f"{proj}/collections/bases/base-1", headers=mh)
        check(jbody(body)["document"]["title"] == "备份测试表",
              "document restored")
        status, _, body = http("GET", f"{proj}/files/{file_id}", headers=mh)
        check(status == 200 and body.decode() == "附件内容-hello",
              "attachment bytes restored")
        _, _, body = http("GET", "/api/backups/bitable", headers=mh)
        reasons = [b["reason"] for b in jbody(body)["backups"]]
        check("pre-restore" in reasons and "manual" in reasons,
              f"backup list shows manual + pre-restore ({reasons})")

        # --- export / import round-trip ---------------------------------
        status, headers, pkg = http(
            "GET", f"/api/backups/bitable/{snap_id}/download", headers=mh)
        check(status == 200 and pkg[:2] == b"PK"
              and ".jmbak" in str(headers.get("Content-Disposition") or headers.get("content-disposition") or ""),
              "export downloads .jmbak package")
        status, _, body = http("POST", "/api/backups/bitable/import",
                               headers={**mh, "Content-Type": "application/octet-stream"},
                               raw=pkg)
        check(status == 201 and jbody(body)["reason"] == "import",
              "imported package stored with reason=import")
        tampered = bytearray(pkg)
        tampered[len(tampered) // 2] ^= 0xFF
        status, _, _ = http("POST", "/api/backups/bitable/import",
                            headers={**mh, "Content-Type": "application/octet-stream"},
                            raw=bytes(tampered))
        check(status == 422, "tampered package import rejected 422")
        status, _, _ = http("POST", "/api/backups/notes/import",
                            headers={**mh, "Content-Type": "application/octet-stream"},
                            raw=pkg)
        check(status == 422, "package for other project import rejected 422")

        # --- corrupt on-disk package: restore refused, data intact ------
        corrupt_id = "corrupt-probe-1"
        with open(os.path.join(DATA_DIR, "backups", "bitable",
                               f"{corrupt_id}.jmbak"), "wb") as f:
            f.write(bytes(tampered))
        status, _, _ = http(
            "POST", f"/api/backups/bitable/{corrupt_id}/restore", {}, mh)
        check(status == 422, "corrupt package restore rejected 422")
        _, _, body = http("GET", f"{proj}/kv/probe", headers=mh)
        check(jbody(body)["value"] == {"n": 42},
              "live data intact after refused restore")
        http("DELETE", f"/api/backups/bitable/{corrupt_id}", headers=mh)
        check(http("DELETE", "/api/backups/bitable/%2e%2e%2fetc", headers=mh)[0]
              in (400, 404), "path traversal backup id rejected")

        # --- destructive guard: forged console cookie must not bypass --
        # Regression (slice 28): guard_destructive used to accept any
        # Cookie header containing "jm_console=" without verifying
        # the session, so a member user (or API key) could restore /
        # delete backups on a require_auth project by forging it.
        status, headers, body = http("POST", "/console/login",
                                     {"token": master_token()})
        console_cookie = next(
            v for k, v in headers.items()
            if k.lower() == "set-cookie").split(";")[0]
        ch = {"Cookie": console_cookie, "X-CSRF-Token": jbody(body)["csrf"]}
        _, _, body = http("POST", f"{proj}/auth/register",
                          {"email": "admin@example.com",
                           "password": "admin-pass-123"}, bh)
        admin_sess = {"X-JM-User-Session": jbody(body)["session_token"]}
        _, _, body = http("POST", f"{proj}/auth/register",
                          {"email": "member@example.com",
                           "password": "member-pass-123"}, bh)
        member_sess = {"X-JM-User-Session": jbody(body)["session_token"]}
        check(jbody(body)["user"]["role"] == "member",
              "second user is member for guard regression")
        status, _, _ = http(
            "PUT", "/api/console/projects/bitable/auth-settings",
            {"require_auth": True}, ch)
        check(status == 200, "require_auth enabled for guard regression")
        forged = {**bh, **member_sess, "Cookie": "jm_console=forged-value"}
        check(http("POST", f"{proj}/backups/{snap_id}/restore", {},
                   forged)[0] == 403,
              "member + forged jm_console cookie restore 403")
        check(http("DELETE", f"{proj}/backups/{snap_id}",
                   headers=forged)[0] == 403,
              "member + forged jm_console cookie delete 403")
        check(http("POST", f"{proj}/backups/{snap_id}/restore", {},
                   {**bh, **member_sess})[0] == 403,
              "member without console cookie restore 403")
        check(http("POST", f"{proj}/backups/{snap_id}/restore", {},
                   {**bh, **member_sess,
                    "Cookie": console_cookie})[0] == 200,
              "member + valid console session restore 200 (operator)")
        # The restore above rolled the project DB back to before
        # these users existed (auth tables are part of the
        # snapshot), so re-register: first user is admin again.
        _, _, body = http("POST", f"{proj}/auth/register",
                          {"email": "admin2@example.com",
                           "password": "admin-pass-123"}, bh)
        check(jbody(body)["user"]["role"] == "admin",
              "re-registered first user is admin after restore")
        admin_sess = {"X-JM-User-Session": jbody(body)["session_token"]}
        st, _, bd = http("POST", f"{proj}/backups/{snap_id}/restore", {},
                         {**bh, **admin_sess})
        check(st == 200, f"admin user restore 200 (got {st}: {bd[:200]})")
        http("PUT", "/api/console/projects/bitable/auth-settings",
             {"require_auth": False}, ch)

        # --- scheduled backup + rotation --------------------------------
        for _ in range(2):
            http("POST", "/api/backups/bitable",
                 {"reason": "scheduled", "label": "旧定时"}, mh)
        status, _, body = http(
            "PUT", "/api/backups/bitable/schedule",
            {"enabled": True, "interval_secs": 10, "keep": 2}, mh)
        check(status == 200 and jbody(body)["enabled"], "schedule enabled")
        deadline = time.time() + 30
        scheduled = []
        while time.time() < deadline:
            _, _, body = http("GET", "/api/backups/bitable", headers=mh)
            scheduled = [b for b in jbody(body)["backups"]
                         if b["reason"] == "scheduled"]
            _, _, sbody = http("GET", "/api/backups/bitable/schedule", headers=mh)
            if jbody(sbody)["last_run_at"] > 0 and len(scheduled) == 2:
                break
            time.sleep(1)
        check(len(scheduled) == 2,
              f"scheduled backup fired and rotation keeps 2 (got {len(scheduled)})")
        _, _, body = http("GET", "/api/backups/bitable", headers=mh)
        check(any(b["reason"] == "manual" for b in jbody(body)["backups"]),
              "manual snapshots survive rotation")
        http("PUT", "/api/backups/bitable/schedule",
             {"enabled": False, "interval_secs": 86400, "keep": 7}, mh)

        # --- Console backups tab -----------------------------------------
        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}", "--window-size=1280,900",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-backup-')}",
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
        cdp.eval("document.querySelector('#nav button[data-tab=\"backups\"]').click(); true")
        cdp.wait_for("document.getElementById('bk-project')",
                     "console backups tab rendered")
        cdp.eval(
            "const s=document.getElementById('bk-project');"
            "if(s.value!=='bitable'){s.value='bitable';"
            "s.dispatchEvent(new Event('change'));} true")
        cdp.wait_for(
            "document.getElementById('tab-backups').innerText.includes('验证快照')",
            "console backups tab lists snapshot")
        cdp.wait_for(
            "document.getElementById('tab-backups').innerText.includes('定时备份') && "
            "document.getElementById('bk-create')",
            "console backups tab shows schedule form")
        before = cdp.eval(
            "document.querySelectorAll('#bk-list tbody tr, #bk-list tr').length")
        cdp.eval("document.getElementById('bk-create').click(); true")
        cdp.wait_for(
            "document.getElementById('msg').innerText.includes('快照已创建')",
            "console create snapshot from UI")
        time.sleep(0.8)
        cdp.screenshot(os.path.join(
            ROOT, "docs/screenshots/35-console-backups.png"))
        print(f"ok: backup rows before UI create: {before}")

        print("\nALL BACKUP CHECKS PASSED")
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
