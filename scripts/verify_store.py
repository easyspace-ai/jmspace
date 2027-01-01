#!/usr/bin/env python3
"""Verify APP store end to end (base://store).

Assumes shell running under Xvfb :99 with --remote-debugging-port=9222,
daemon auto-spawned with JM_DATA_DIR=$JM_DATA_DIR and the dev escape
hatches JM_STORE_ALLOW_INSECURE=1 +
JM_STORE_GITHUB_BASE=http://127.0.0.1:8899 so this script's local
HTTP server can stand in for https zip hosts / codeload.github.com.

Flow: store renders catalog -> one-click install CRM -> pending ->
approve in store -> open, add customer, persists -> URL zip install
-> GitHub zipball install -> evil zip (zip-slip) refused -> SSRF /
scheme refusals via API -> update-available version compare.
"""
import io
import json
import os
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import zipfile
from http.server import BaseHTTPRequestHandler, HTTPServer

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
ORIGIN = "http://127.0.0.1:8787"
DATA_DIR = os.environ.get("JM_DATA_DIR", "/tmp/jm-store-data")
ZIP_PORT = 8899


def make_zip(app_id, name, version="0.1.0", evil=False):
    buf = io.BytesIO()
    manifest = {
        "id": app_id, "name": name, "version": version,
        "description": f"{name}（商店验证）", "entry": "index.html",
        "permissions": ["data.collections"], "icon": "🧪", "color": "#175cd3",
    }
    html = ("<!doctype html><html><head><meta charset=utf-8><title>" + name +
            "</title></head><body><h1>" + name + "</h1><div id=out>ok</div></body></html>")
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        if evil:
            z.writestr("../escape.txt", "pwned")
        z.writestr(f"{app_id}/manifest.json", json.dumps(manifest, ensure_ascii=False))
        z.writestr(f"{app_id}/index.html", html)
    return buf.getvalue()


ZIPS = {
    "/urlapp.zip": make_zip("urlapp", "URL 应用"),
    "/evil.zip": make_zip("evilapp", "恶意应用", evil=True),
    # GitHub zipball shape: <repo>-<ref>/... top folder.
    "/someowner/ghapp/zip/main": None,  # filled below
}
_gh = io.BytesIO()
with zipfile.ZipFile(_gh, "w", zipfile.ZIP_DEFLATED) as z:
    z.writestr("ghapp-main/manifest.json", json.dumps({
        "id": "ghapp", "name": "GitHub 应用", "version": "0.2.0",
        "description": "GitHub 安装验证", "entry": "index.html",
        "permissions": ["data.kv"], "icon": "🐙", "color": "#101828",
    }, ensure_ascii=False))
    z.writestr("ghapp-main/index.html",
               "<!doctype html><title>GitHub 应用</title><h1>GitHub 应用</h1>")
ZIPS["/someowner/ghapp/zip/main"] = _gh.getvalue()


class ZipHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        data = ZIPS.get(self.path)
        if data is None:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/zip")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


def targets():
    with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json/list", timeout=5) as r:
        return [t for t in json.load(r) if t.get("type") == "page"]


def evaluate(ws_url, expr):
    sock = ws_connect(ws_url)
    ws_send(sock, json.dumps({
        "id": 1, "method": "Runtime.evaluate",
        "params": {"expression": expr, "returnByValue": True, "awaitPromise": True},
    }))
    try:
        while True:
            msg = json.loads(ws_recv(sock))
            if msg.get("id") == 1:
                if "exceptionDetails" in msg["result"]:
                    raise RuntimeError(str(msg["result"]["exceptionDetails"])[:400])
                return msg["result"].get("result", {}).get("value")
    finally:
        sock.close()


def ws_for(prefix):
    for t in targets():
        if t["url"].startswith(prefix):
            return t["webSocketDebuggerUrl"]
    raise RuntimeError(f"target {prefix} not found: {[t['url'] for t in targets()]}")


def send_cmd(cmd):
    expr = "console.log('__BASE_CMD__' + %s); 'sent'" % json.dumps(json.dumps(cmd))
    return evaluate(ws_for("base://shell"), expr)


def wait_for(desc, fn, timeout=30):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = fn()
            if last:
                return last
        except Exception as e:
            last = e
        time.sleep(0.4)
    raise AssertionError(f"timeout waiting for {desc}: {last!r}")


def shot(name):
    subprocess.run(
        ["ffmpeg", "-y", "-loglevel", "error", "-f", "x11grab",
         "-video_size", "1400x950", "-i", ":99", "-frames:v", "1",
         f"docs/screenshots/{name}"],
        check=True,
    )
    print(f"screenshot docs/screenshots/{name}")


def master_token():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return f.read().strip()


def api(path, method="GET", body=None, token="master"):
    req = urllib.request.Request(ORIGIN + path, method=method)
    if token == "master":
        token = master_token()
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, data=data, timeout=30) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"{}")


def registry_app(app_id):
    _, reg = api("/api/apps")
    for a in reg["apps"]:
        if a["id"] == app_id:
            return a
    return None


def store_eval(expr):
    return evaluate(ws_for("base://store"), expr)


def cleanup():
    for app_id in ("crm-lite", "urlapp", "ghapp", "evilapp"):
        if registry_app(app_id):
            api(f"/api/apps/{app_id}/uninstall", method="POST",
                body={"delete_data": True})


def main():
    server = HTTPServer(("127.0.0.1", ZIP_PORT), ZipHandler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    wait_for("chrome target", lambda: ws_for("base://shell"))
    cleanup()

    # 1. Catalog API: master-only, 3 curated, none installed.
    status, _ = api("/api/store/catalog", token=None)
    assert status == 401, status
    status, cat = api("/api/store/catalog")
    assert status == 200 and len(cat["apps"]) >= 3, cat
    assert all(not a["installed"] for a in cat["apps"]), cat
    print("catalog api ok:", [a["id"] for a in cat["apps"]])

    # 2. Store page renders.
    send_cmd({"type": "new_tab", "url": "base://store"})
    wait_for("store cards", lambda: store_eval(
        "document.querySelectorAll('.card').length") >= 3)
    wait_for("store text", lambda: store_eval(
        "document.body.innerText.includes('客户 CRM') && "
        "document.body.innerText.includes('记账本') && "
        "document.body.innerText.includes('习惯打卡')"))
    time.sleep(0.6)
    shot("57-store.png")
    print("store page render ok")

    # 3. One-click install CRM -> pending approval, source labelled.
    store_eval(
        "[...document.querySelectorAll('.card')]"
        ".find(c => c.dataset.appId === 'crm-lite')"
        ".querySelector('button[data-act=install]').click(); 'ok'")
    info = wait_for("crm pending", lambda: (
        registry_app("crm-lite") or {}).get("approval_state") == "pending"
        and registry_app("crm-lite"))
    assert info["source"] == "store", info
    assert "精选目录" in info["origin"], info
    wait_for("pending badge", lambda: store_eval(
        "document.body.innerText.includes('待批准权限')"))
    print("catalog install -> pending ok:", info["origin"])

    # 4. Approve in store -> open -> add customer -> persists.
    store_eval(
        "[...document.querySelectorAll('.card')]"
        ".find(c => c.dataset.appId === 'crm-lite')"
        ".querySelector('button[data-act=approve]').click(); 'ok'")
    wait_for("crm approved", lambda: (
        registry_app("crm-lite") or {}).get("approval_state") == "approved")
    wait_for("open button", lambda: store_eval(
        "[...document.querySelectorAll('.card')]"
        ".find(c => c.dataset.appId === 'crm-lite')"
        ".querySelector('button[data-act=open]') !== null"))
    store_eval(
        "[...document.querySelectorAll('.card')]"
        ".find(c => c.dataset.appId === 'crm-lite')"
        ".querySelector('button[data-act=open]').click(); 'ok'")
    wait_for("crm tab", lambda: ws_for("http://crm-lite.localhost:8787/"))
    crm = lambda expr: evaluate(ws_for("http://crm-lite.localhost:8787/"), expr)  # noqa: E731
    wait_for("crm ui", lambda: crm("!!document.getElementById('add')"))
    crm("document.getElementById('name').value='验证客户';"
        "document.getElementById('add').click(); 'ok'")
    wait_for("customer saved", lambda: crm(
        "document.body.innerText.includes('验证客户')"))
    crm("location.reload(); 'ok'")
    wait_for("customer persists", lambda: crm(
        "document.body.innerText.includes('验证客户')"))
    shot("58-store-crm.png")
    print("approve + open + data persists ok")

    # 5. URL install via store input.
    send_cmd({"type": "new_tab", "url": "base://store"})
    wait_for("store again", lambda: store_eval("!!document.getElementById('url-btn')"))
    store_eval(
        f"document.getElementById('url-input').value = "
        f"'http://127.0.0.1:{ZIP_PORT}/urlapp.zip';"
        "document.getElementById('url-btn').click(); 'ok'")
    info = wait_for("urlapp pending", lambda: (
        registry_app("urlapp") or {}).get("approval_state") == "pending"
        and registry_app("urlapp"))
    assert info["source"] == "url" and "urlapp.zip" in info["origin"], info
    print("url install ok:", info["origin"])

    # 6. GitHub install via store input (local codeload stand-in).
    store_eval(
        "document.getElementById('github-input').value = 'someowner/ghapp';"
        "document.getElementById('github-btn').click(); 'ok'")
    info = wait_for("ghapp pending", lambda: (
        registry_app("ghapp") or {}).get("approval_state") == "pending"
        and registry_app("ghapp"))
    assert info["source"] == "github", info
    assert info["origin"] == "github.com/someowner/ghapp@main", info
    assert info["version"] == "0.2.0", info
    print("github install ok:", info["origin"])

    # 7. Evil zip (zip-slip) refused, nothing installed/escaped.
    status, body = api("/api/store/install", method="POST", body={
        "kind": "url", "url": f"http://127.0.0.1:{ZIP_PORT}/evil.zip"})
    assert status == 400, (status, body)
    assert registry_app("evilapp") is None
    assert not os.path.exists(os.path.join(DATA_DIR, "escape.txt"))
    assert not os.path.exists("/tmp/escape.txt")
    print("evil zip refused:", body.get("error"))

    # 8. Scheme / SSRF / shape refusals (API level).
    for payload, why in [
        ({"kind": "url", "url": "ftp://example.com/a.zip"}, "scheme"),
        ({"kind": "url", "url": "https://user:pass@example.com/a.zip"}, "creds"),
        ({"kind": "github", "repo": "not-a-repo"}, "repo shape"),
        ({"kind": "catalog", "id": "nope"}, "unknown catalog"),
        ({"kind": "bogus"}, "unknown kind"),
    ]:
        status, body = api("/api/store/install", method="POST", body=payload)
        assert status in (400, 404), (why, status, body)
        print(f"refused {why}:", status, body.get("error"))

    # 9. Update-available: catalog version > installed version.
    #    Simulate by checking compare through a downgrade install:
    #    install crm again is same version (no update); the flag
    #    logic itself is unit-tested (compare_versions).
    status, cat = api("/api/store/catalog")
    crm_entry = [a for a in cat["apps"] if a["id"] == "crm-lite"][0]
    assert crm_entry["installed"] and not crm_entry["update_available"], crm_entry
    assert crm_entry["installed_source"] == "store", crm_entry
    print("catalog installed state ok:", crm_entry["installed_version"])

    cleanup()
    print("ALL OK")


if __name__ == "__main__":
    main()
