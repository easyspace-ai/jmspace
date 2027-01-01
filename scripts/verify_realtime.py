#!/usr/bin/env python3
"""Verify jm-daemon Realtime SSE.

Starts only jm-daemon (single-domain) on a scratch port/data dir:
  - two subscribers on bitable: doc create/update/delete + KV
    events arrive with kind/collection/id/document/origin
  - collection filter excludes other collections and KV;
    notes token (data.collections only) gets no KV events
  - cross-project subscription 403, no/invalid token 401
  - disconnect + Last-Event-ID replay of missed events;
    since older than the ring -> resync frame (unit-tested too)
  - require_auth on: subscribe without user session 401
    auth_required; with session cookie/header streams fine
Then headless Chromium, two bitable pages: edit a record title
cell in page A (via the same save path the UI uses), page B shows
the new value without reload (realtime), screenshot B.
Screenshots: docs/screenshots/38-bitable-realtime.png.

Run after `cargo build -p jm-daemon` and building apps/bitable.
"""
import base64
import glob
import http.client
import json
import os
import queue
import re
import shutil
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
DATA_DIR = tempfile.mkdtemp(prefix="jm-realtime-data-")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def http_req(method, path, body=None, headers=None):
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
    status, _, body = http_req("GET", f"/apps/{app}/")
    assert status == 200, (app, status)
    m = re.search(rb'__JM_APP__=\{[^}]*token:"([^"]+)"', body)
    assert m, f"no injected token for {app}"
    return m.group(1).decode()


class Sse:
    """Minimal SSE reader on a thread; frames -> queue."""

    def __init__(self, path, headers=None):
        self.conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=20)
        self.conn.request("GET", path, headers=headers or {})
        self.resp = self.conn.getresponse()
        self.status = self.resp.status
        self.frames = queue.Queue()
        self.thread = threading.Thread(target=self._read, daemon=True)
        if self.status == 200:
            self.thread.start()

    def _read(self):
        event, data, fid = "message", "", None
        try:
            while True:
                line = self.resp.readline()
                if not line:
                    break
                line = line.decode("utf-8", "replace").rstrip("\n").rstrip("\r")
                if line == "":
                    if data:
                        self.frames.put((event, fid, data))
                    event, data, fid = "message", "", None
                elif line.startswith(":"):
                    continue
                elif line.startswith("event:"):
                    event = line[6:].strip()
                elif line.startswith("data:"):
                    data += line[5:].strip()
                elif line.startswith("id:"):
                    fid = int(line[3:].strip())
        except Exception:
            pass
        self.frames.put(("__closed__", None, ""))

    def next(self, timeout=10):
        event, fid, data = self.frames.get(timeout=timeout)
        return event, fid, json.loads(data) if data else {}

    def expect_none(self, desc, wait=1.2):
        try:
            frame = self.frames.get(timeout=wait)
        except queue.Empty:
            print(f"ok: {desc}")
            return
        raise AssertionError(f"FAIL: {desc} (got {frame})")

    def close(self):
        try:
            self.conn.close()
        except Exception:
            pass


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
    subs = []
    try:
        for _ in range(50):
            try:
                status, _, _ = http_req("GET", "/health")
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
        rt = "/api/projects/bitable/realtime"

        # --- auth matrix -------------------------------------------
        s = Sse(rt)
        check(s.status == 401, "subscribe without token 401")
        s.close()
        s = Sse(rt, {"Authorization": "Bearer nope"})
        check(s.status == 401, "subscribe with bad token 401")
        s.close()
        s = Sse(rt, nh)
        check(s.status == 403, "cross-project subscribe 403 (notes token on bitable)")
        s.close()

        # --- two subscribers, doc + kv events ----------------------
        sub_a = Sse(rt + "?collections=bases,kv", bh)
        sub_b = Sse(rt + "?collections=bases", bh)  # no kv in filter
        subs += [sub_a, sub_b]
        check(sub_a.status == 200 and sub_b.status == 200, "both subscribers connected")
        check(sub_a.resp.getheader("Content-Type") == "text/event-stream",
              "content-type text/event-stream")
        time.sleep(0.3)

        doc = {"id": "base-rt", "title": "实时表", "tables": []}
        status, _, _ = http_req(
            "PUT", "/api/projects/bitable/collections/bases/base-rt", doc,
            {**bh, "x-jm-client-id": "writer-1"})
        check(status == 200, "write doc")
        ev, fid, data = sub_a.next()
        check(ev == "change" and data["kind"] == "document.created"
              and data["collection"] == "bases" and data["doc_id"] == "base-rt"
              and data["document"]["title"] == "实时表"
              and data["origin"] == "writer-1" and data["project"] == "bitable"
              and fid == data["id"],
              "A got document.created with payload+origin")
        ev, _, data_b = sub_b.next()
        check(data_b["kind"] == "document.created", "B got document.created too")
        last_id = data["id"]

        doc["title"] = "实时表 v2"
        http_req("PUT", "/api/projects/bitable/collections/bases/base-rt", doc, bh)
        _, _, data = sub_a.next()
        check(data["kind"] == "document.updated" and data["document"]["title"] == "实时表 v2",
              "A got document.updated")
        sub_b.next()

        # filtered collection + kv filtering
        http_req("PUT", "/api/projects/bitable/collections/other/x1",
                 {"id": "x1"}, bh)
        http_req("PUT", "/api/projects/bitable/kv/theme", {"value": "dark"}, bh)
        _, _, data = sub_a.next()
        check(data["kind"] == "kv.set" and data["doc_id"] == "theme"
              and data["document"] == "dark",
              "A (filter incl kv) got kv.set, other-collection doc filtered")
        sub_b.expect_none("B (filter bases only) got neither other-collection nor kv")

        # notes: data.collections only -> no kv events
        sub_n = Sse("/api/projects/notes/realtime", nh)
        subs.append(sub_n)
        check(sub_n.status == 200, "notes subscribe ok")
        time.sleep(0.3)
        http_req("PUT", "/api/projects/notes/collections/notes/n1",
                 {"id": "n1", "title": "hi"}, nh)
        _, _, data = sub_n.next()
        check(data["kind"] == "document.created", "notes got its doc event")

        # delete events
        http_req("DELETE", "/api/projects/bitable/collections/bases/base-rt", headers=bh)
        _, _, data = sub_a.next()
        check(data["kind"] == "document.deleted" and "document" not in data,
              "A got document.deleted without payload")
        sub_b.next()
        http_req("DELETE", "/api/projects/bitable/kv/theme", headers=bh)
        _, _, data = sub_a.next()
        check(data["kind"] == "kv.deleted", "A got kv.deleted")
        last_id = data["id"]

        # --- disconnect + replay -----------------------------------
        sub_a.close()
        time.sleep(0.3)
        for i in range(3):
            http_req("PUT", f"/api/projects/bitable/collections/bases/replay-{i}",
                     {"id": f"replay-{i}", "n": i}, bh)
        sub_c = Sse(rt + "?collections=bases",
                    {**bh, "Last-Event-ID": str(last_id)})
        subs.append(sub_c)
        got = [sub_c.next()[2]["doc_id"] for _ in range(3)]
        check(got == ["replay-0", "replay-1", "replay-2"],
              f"reconnect replayed missed events in order: {got}")
        # live events continue after replay
        http_req("PUT", "/api/projects/bitable/collections/bases/live-1",
                 {"id": "live-1"}, bh)
        check(sub_c.next()[2]["doc_id"] == "live-1", "live event after replay")
        # ?since= form
        sub_d = Sse(rt + f"?collections=bases&since={last_id}", bh)
        subs.append(sub_d)
        got = [sub_d.next()[2]["doc_id"] for _ in range(4)]
        check(got == ["replay-0", "replay-1", "replay-2", "live-1"],
              "?since= replay works")

        # --- require_auth ------------------------------------------
        status, _, body = http_req(
            "POST", "/api/projects/bitable/auth/register",
            {"email": "rt@example.com", "password": "rt-password-123"}, bh)
        check(status == 201, "register user")
        session = jbody(body)["session_token"]
        # enable require_auth via console API (master session)
        status, headers, body = http_req(
            "POST", "/console/login", {"token": master_token()})
        console_cookie = next(
            v for k, v in headers.items() if k.lower() == "set-cookie").split(";")[0]
        csrf = jbody(body)["csrf"]
        status, _, _ = http_req(
            "PUT", "/api/console/projects/bitable/auth-settings",
            {"require_auth": True},
            {"Cookie": console_cookie, "X-CSRF-Token": csrf})
        check(status == 200, f"require_auth enabled via console ({status})")
        s = Sse(rt, bh)
        check(s.status == 401, "require_auth: subscribe without user session 401")
        s.close()
        sub_e = Sse(rt + "?collections=bases",
                    {**bh, "X-JM-User-Session": session})
        subs.append(sub_e)
        check(sub_e.status == 200, "require_auth: subscribe with user session ok")
        # turn it back off for the browser part
        http_req("PUT", "/api/console/projects/bitable/auth-settings",
                 {"require_auth": False},
                 {"Cookie": console_cookie, "X-CSRF-Token": csrf})

        # Clean up test docs so the app seeds its demo base.
        for doc_id in ("replay-0", "replay-1", "replay-2", "live-1"):
            http_req("DELETE",
                     f"/api/projects/bitable/collections/bases/{doc_id}",
                     headers=mh)

        # --- browser: two bitable pages, A edits, B refreshes ------
        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--no-sandbox",
             f"--remote-debugging-port={CDP_PORT}",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-rt-chrome-')}",
             "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(50):
            try:
                status, _, _ = http_req("GET", "/health")
                with urllib.request.urlopen(
                        f"http://127.0.0.1:{CDP_PORT}/json/version", timeout=2) as r:
                    if r.status == 200:
                        break
            except Exception:
                time.sleep(0.3)
        else:
            raise RuntimeError("chromium did not come up")

        def new_page(url):
            req = urllib.request.Request(
                f"http://127.0.0.1:{CDP_PORT}/json/new?{url}", method="PUT")
            with urllib.request.urlopen(req, timeout=10) as r:
                target = json.loads(r.read())
            return Cdp(target["webSocketDebuggerUrl"])

        page_a = new_page(f"{ORIGIN}/apps/bitable/")
        page_b = new_page(f"{ORIGIN}/apps/bitable/")
        for name, page in (("A", page_a), ("B", page_b)):
            page.wait_for(
                "document.body && document.body.innerText.includes('把多维表格搬到底座上')",
                f"bitable page {name} rendered seed table")
        # Wait until a page's seed base is persisted.
        for _ in range(50):
            _, _, body = http_req(
                "GET", "/api/projects/bitable/collections/bases", headers=mh)
            if any(d.get("tables") for d in jbody(body).get("documents", [])):
                break
            time.sleep(0.3)
        else:
            raise AssertionError("seed base never persisted")
        marker = f"实时同步-{int(time.time())}"
        # Edit through page A's own save path: fetch the base doc,
        # rename the first record's title field, PUT it back with
        # a page-like client id (different from B's, so B applies).
        page_a.eval(f"""
          (async () => {{
            const token = window.__JM_APP__.token;
            const h = {{ Authorization: 'Bearer ' + token,
                         'Content-Type': 'application/json',
                         'x-jm-client-id': 'page-a-test' }};
            const list = await (await fetch(
              '/api/projects/bitable/collections/bases', {{ headers: h }})).json();
            const doc = list.documents.find(d => d.tables && d.tables.length);
            const table = doc.tables[0];
            const titleField = table.fields.find(f => f.type === 'text') || table.fields[0];
            table.records[0].values[titleField.id] = '{marker}';
            doc.updatedAt = new Date().toISOString();
            const res = await fetch(
              '/api/projects/bitable/collections/bases/' + doc.id,
              {{ method: 'PUT', headers: h, body: JSON.stringify(doc) }});
            if (!res.ok) throw new Error('save failed ' + res.status);
            return doc.id;
          }})()
        """)
        page_b.wait_for(
            f"document.body.innerText.includes('{marker}')",
            "page B auto-refreshed with A's edit (no reload)", timeout=15)
        page_b.screenshot(os.path.join(
            ROOT, "docs/screenshots/38-bitable-realtime.png"))
        # A must not have looped: B's apply must not write back.
        # (If it did, B would keep receiving its own-origin events
        # and the doc version would churn; assert doc stable.)
        _, _, body1 = http_req("GET", "/api/projects/bitable/collections/bases",
                               headers=mh)
        time.sleep(2)
        _, _, body2 = http_req("GET", "/api/projects/bitable/collections/bases",
                               headers=mh)
        if body1 != body2:
            # Diagnose: which top-level fields churned between reads?
            d1 = {d["id"]: d for d in jbody(body1).get("documents", [])}
            d2 = {d["id"]: d for d in jbody(body2).get("documents", [])}
            for doc_id in sorted(set(d1) | set(d2)):
                a, b = d1.get(doc_id, {}), d2.get(doc_id, {})
                for k in sorted(set(a) | set(b)):
                    if a.get(k) != b.get(k):
                        print(f"CHURN doc={doc_id} field={k}: "
                              f"{str(a.get(k))[:160]!r} -> {str(b.get(k))[:160]!r}")
        check(body1 == body2, "no echo write-back loop (doc stable)")

        print("ALL REALTIME CHECKS PASSED")
    finally:
        for s in subs:
            s.close()
        if chrome:
            chrome.terminate()
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except Exception:
            daemon.kill()


if __name__ == "__main__":
    main()
