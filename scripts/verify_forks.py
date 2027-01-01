#!/usr/bin/env python3
"""Verify fork/merge/undo end to end.

Self-contained daemon on a scratch port/data dir:
seed main data -> fork write (main unchanged) -> field diff ->
merge -> undo restores -> conflict (main moved during fork)
fail/fork/main strategies -> reject discards -> MCP write_data
fork flow (pending approve merges, reject discards, fork_id
append) -> console forks page screenshot (headless chromium
if available).

Run after `cargo build -p jm-daemon -p jm-mcp`.
"""
import json
import os
import base64
import glob
import shutil
import time
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
PORT = 18788
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-fork-data-")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def api(method, path, body=None, expect_error=False):
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        token = f.read().strip()
    req = urllib.request.Request(
        ORIGIN + path, method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {token}",
                 "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            raw = r.read()
            return r.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as e:
        if not expect_error:
            raise
        return e.code, json.loads(e.read() or b"{}")


def doc(project, collection, doc_id):
    status, body = api("GET", f"/api/projects/{project}/collections/{collection}/{doc_id}",
                       expect_error=True)
    return None if status == 404 else body["document"]


def kv(project, key):
    status, body = api("GET", f"/api/projects/{project}/kv/{key}", expect_error=True)
    return None if status == 404 else body.get("value", body)


def main():
    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", os.path.join(ROOT, "apps")],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(100):
            try:
                with urllib.request.urlopen(ORIGIN + "/health", timeout=2) as r:
                    if r.status == 200:
                        break
            except Exception:
                pass
        else:
            raise RuntimeError("daemon did not start")

        P = "playground"
        # Seed main.
        api("PUT", f"/api/projects/{P}/collections/customers/c1",
            {"id": "c1", "name": "张三", "city": "深圳", "level": 1})
        api("PUT", f"/api/projects/{P}/kv/greeting", {"value": "hello"})

        # Fork + writes: main unchanged, diff field-level.
        _, fork = api("POST", "/api/forks",
                      {"project": P, "source": "test", "title": "批量更新"})
        fid = fork["id"]
        api("POST", f"/api/forks/{fid}/write",
            {"op": "doc_put", "collection": "customers", "id": "c1",
             "document": {"id": "c1", "name": "张三", "city": "广州", "level": 2}})
        api("POST", f"/api/forks/{fid}/write",
            {"op": "doc_put", "collection": "customers", "id": "c2",
             "document": {"id": "c2", "name": "李四"}})
        api("POST", f"/api/forks/{fid}/write",
            {"op": "kv_put", "key": "greeting", "value": "你好"})
        check(doc(P, "customers", "c1")["city"] == "深圳", "fork write leaves main unchanged")
        check(doc(P, "customers", "c2") is None, "fork-added doc not in main")
        _, diff = api("GET", f"/api/forks/{fid}")
        check(diff["change_count"] == 3 and diff["conflict_count"] == 0, "diff counts")
        c1 = [c for c in diff["changes"] if c["item_id"] == "c1"][0]
        fields = {f["field"]: f for f in c1["fields"]}
        check(fields["city"]["base"] == "深圳" and fields["city"]["fork"] == "广州",
              "field-level diff city")
        check(fields["level"]["change"] == "modified", "field-level diff level")

        # Merge, then undo restores per document.
        _, merged = api("POST", f"/api/forks/{fid}/merge", {"strategy": "fail"})
        check(merged["applied"] == 3, "merge applied 3")
        check(doc(P, "customers", "c1")["city"] == "广州", "merged doc in main")
        check(doc(P, "customers", "c2")["name"] == "李四", "merged new doc in main")
        _, undone = api("POST", f"/api/forks/{fid}/undo", {})
        check(undone["restored"] == 3, "undo restored 3")
        check(doc(P, "customers", "c1")["city"] == "深圳", "undo restores modified doc")
        check(doc(P, "customers", "c2") is None, "undo removes added doc")
        check(kv(P, "greeting") == "hello", "undo restores kv")

        # Conflict: main moves during fork.
        _, fork2 = api("POST", "/api/forks", {"project": P, "source": "test", "title": "冲突"})
        f2 = fork2["id"]
        api("POST", f"/api/forks/{f2}/write",
            {"op": "doc_put", "collection": "customers", "id": "c1",
             "document": {"id": "c1", "name": "张三", "city": "北京", "level": 1}})
        api("PUT", f"/api/projects/{P}/collections/customers/c1",
            {"id": "c1", "name": "张三", "city": "上海", "level": 1})
        _, diff2 = api("GET", f"/api/forks/{f2}")
        check(diff2["conflict_count"] == 1, "conflict detected in diff")
        status, _ = api("POST", f"/api/forks/{f2}/merge", {"strategy": "fail"},
                        expect_error=True)
        check(status == 409, "merge fail strategy -> 409")
        check(doc(P, "customers", "c1")["city"] == "上海", "failed merge applied nothing")
        _, m2 = api("POST", f"/api/forks/{f2}/merge", {"strategy": "main"})
        check(m2["skipped"] == 1 and doc(P, "customers", "c1")["city"] == "上海",
              "main strategy keeps main, skips conflict")

        _, fork3 = api("POST", "/api/forks", {"project": P, "source": "test", "title": "覆盖"})
        f3 = fork3["id"]
        api("POST", f"/api/forks/{f3}/write",
            {"op": "kv_put", "key": "greeting", "value": "fork-wins"})
        api("PUT", f"/api/projects/{P}/kv/greeting", {"value": "main-moved"})
        api("POST", f"/api/forks/{f3}/merge", {"strategy": "fork"})
        check(kv(P, "greeting") == "fork-wins", "fork strategy overwrites conflict")
        # Undo conflict guard: move main past merged value.
        api("PUT", f"/api/projects/{P}/kv/greeting", {"value": "newer"})
        status, _ = api("POST", f"/api/forks/{f3}/undo", {}, expect_error=True)
        check(status == 409, "undo refuses to clobber newer edit")
        api("POST", f"/api/forks/{f3}/undo", {"force": True})
        check(kv(P, "greeting") == "main-moved", "forced undo restores pre-merge")

        # Reject discards.
        _, fork4 = api("POST", "/api/forks", {"project": P, "source": "test", "title": "拒绝"})
        f4 = fork4["id"]
        api("POST", f"/api/forks/{f4}/write",
            {"op": "doc_delete", "collection": "customers", "id": "c1"})
        api("POST", f"/api/forks/{f4}/reject", {})
        check(doc(P, "customers", "c1") is not None, "rejected fork delete not applied")

        # MCP write_data fork flow via master call endpoint.
        api("POST", "/api/mcp/config", {"enabled": True})

        def mcp(tool, args):
            _, body = api("POST", "/api/mcp/call", {"tool": tool, "arguments": args})
            assert body["ok"], body
            return body["result"]

        w = mcp("write_data", {"project": P, "op": "doc_put", "collection": "customers",
                               "id": "c9", "document": {"id": "c9", "name": "王五"}})
        check(w["status"] == "pending_approval" and w["fork_id"], "mcp write -> fork pending")
        check(doc(P, "customers", "c9") is None, "mcp fork write not in main")
        w2 = mcp("write_data", {"project": P, "op": "kv_put", "key": "batch",
                                "value": 42, "fork_id": w["fork_id"]})
        check(w2["pending_id"] == w["pending_id"], "fork_id append reuses pending item")
        read = mcp("read_data", {"project": P, "kind": "collection",
                                 "collection": "customers", "id": "c9",
                                 "fork_id": w["fork_id"]})
        check(read["document"]["name"] == "王五", "read_data fork overlay")
        api("POST", f"/api/mcp/pending/{w['pending_id']}/approve", {})
        check(doc(P, "customers", "c9")["name"] == "王五", "pending approve merges fork")
        check(kv(P, "batch") == 42, "appended write merged too")

        w3 = mcp("write_data", {"project": P, "op": "doc_delete",
                                "collection": "customers", "id": "c9"})
        api("POST", f"/api/mcp/pending/{w3['pending_id']}/reject", {})
        check(doc(P, "customers", "c9") is not None, "pending reject discards fork")

        # Audit: fork events in unified logs.
        _, logs = api("GET", "/api/logs?source=fork&limit=50", expect_error=True)
        if isinstance(logs, dict) and logs.get("logs"):
            actions = {entry["message"] for entry in logs["logs"]}
            check(any("merged" in a for a in actions), "fork audit in logs")
        else:
            raise AssertionError(f"FAIL: fork audit logs missing: {logs}")

        # Console screenshot with an open fork for review.
        w4 = mcp("write_data", {"project": P, "op": "doc_put", "collection": "customers",
                                "id": "c1", "document": {"id": "c1", "name": "张三",
                                                         "city": "杭州", "level": 3}})
        shot(DATA_DIR)
        print(f"ALL PASS (open fork for screenshot: {w4['fork_id']})")
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except Exception:
            daemon.kill()


def shot(data_dir):
    """Real browser: login to Console, open 分叉审查， screenshot."""
    from cdp_probe import ws_connect, ws_recv, ws_send
    chrome = None
    for pattern in ("~/.cache/ms-playwright/chromium-*/chrome-linux64/chrome",
                    "~/.cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux64/chrome-headless-shell"):
        hits = sorted(glob.glob(os.path.expanduser(pattern)))
        if hits:
            chrome = hits[-1]
            break
    chrome = chrome or shutil.which("chromium") or shutil.which("google-chrome")
    if not chrome:
        print("skip: no chromium for console screenshot")
        return
    with open(os.path.join(data_dir, "master-token")) as f:
        token = f.read().strip()
    profile = tempfile.mkdtemp(prefix="jm-fork-chrome-")
    proc = subprocess.Popen(
        [chrome, "--headless=new", "--no-sandbox", "--disable-gpu",
         "--remote-debugging-port=19224", f"--user-data-dir={profile}",
         "--window-size=1280,1000", "about:blank"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        page = None
        for _ in range(50):
            try:
                with urllib.request.urlopen("http://127.0.0.1:19224/json/list", timeout=2) as r:
                    pages = json.load(r)
                page = next((p for p in pages if p.get("type") == "page"), None)
                if page:
                    break
            except Exception:
                time.sleep(0.3)
        assert page, "no CDP page"
        sock = ws_connect(page["webSocketDebuggerUrl"])
        seq = [0]

        def call(method, **params):
            seq[0] += 1
            mid = seq[0]
            ws_send(sock, json.dumps({"id": mid, "method": method, "params": params}))
            while True:
                msg = json.loads(ws_recv(sock))
                if msg.get("id") == mid:
                    return msg.get("result", {})

        def ev(expr):
            r = call("Runtime.evaluate", expression=expr,
                     returnByValue=True, awaitPromise=True)
            return r.get("result", {}).get("value")

        def wait(expr, desc):
            for _ in range(50):
                if ev(f"!!({expr})"):
                    print(f"ok: {desc}")
                    return
                time.sleep(0.4)
            raise AssertionError(f"timeout: {desc}")

        call("Page.enable")
        call("Page.navigate", url=ORIGIN + "/console")
        wait("document.getElementById('login-token')", "console login shown")
        ev(f"document.getElementById('login-token').value = {json.dumps(token)};"
           "document.getElementById('login-btn').click(); true")
        wait("document.getElementById('app-view').style.display === 'block'",
             "console logged in")
        ev("document.querySelector('#nav button[data-tab=\"forks\"]').click(); true")
        wait("document.getElementById('tab-forks').innerText.includes('待审查') && "
             "document.getElementById('tab-forks').innerText.includes('杭州')",
             "fork review shows open fork diff")
        time.sleep(0.6)
        out = os.path.join(ROOT, "docs/screenshots/32-console-forks.png")
        os.makedirs(os.path.dirname(out), exist_ok=True)
        data = call("Page.captureScreenshot", format="png")["data"]
        with open(out, "wb") as f:
            f.write(base64.b64decode(data))
        print(f"ok: screenshot {out}")
    finally:
        proc.terminate()


if __name__ == "__main__":
    main()
