#!/usr/bin/env python3
"""Verify per-app origins + install/permission approval end to end.

Assumes shell running under Xvfb :99 with --remote-debugging-port=9222
and daemon auto-spawned by the shell with JM_DATA_DIR=$JM_DATA_DIR.

Flow: registry entry URLs are per-app origins -> apex /apps/<id>/
redirects -> notes + bitable open on different origins, cross-origin
token read blocked -> import a test app .zip from the launcher ->
pending approval dialog -> approve -> app writes data -> v2 adds a
permission -> new permission 403 until re-approved, then 200 ->
uninstall keeping data -> reinstall + approve -> data still there.
"""
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request
import zipfile

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
ORIGIN = "http://127.0.0.1:8787"
DATA_DIR = os.environ.get("JM_DATA_DIR", "/tmp/jm-install-data")
PKG_DIR = "/tmp/jm-testapp-pkg"
PKG_ZIP = "/tmp/jm-testapp.zip"

INDEX_HTML = """<!doctype html><html><head><meta charset="utf-8">
<title>测试应用</title></head><body>
<h1>测试应用</h1><div id="out">loading</div>
<script>
var app = window.__JM_APP__;
async function main() {
  var h = { authorization: 'Bearer ' + app.token, 'content-type': 'application/json' };
  var base = '/api/projects/' + app.project;
  var post = await fetch(base + '/collections/items', {
    method: 'POST', headers: h,
    body: JSON.stringify({ id: 'item-1', name: '保留数据验证' }) });
  var list = await (await fetch(base + '/collections/items', { headers: h })).json();
  var kv = await fetch(base + '/kv/probe', {
    method: 'PUT', headers: h, body: JSON.stringify({ value: 42 }) });
  document.getElementById('out').textContent =
    'origin=' + location.origin +
    ' docs=' + (list.documents || []).length +
    ' first=' + ((list.documents || [])[0] || {}).name +
    ' kvStatus=' + kv.status;
}
main().catch(function (e) {
  document.getElementById('out').textContent = 'error ' + e;
});
</script></body></html>
"""


def make_package(version, permissions):
    os.makedirs(PKG_DIR, exist_ok=True)
    manifest = {
        "id": "testapp",
        "name": "测试应用",
        "version": version,
        "description": "安装/审批验证用测试 APP",
        "entry": "index.html",
        "permissions": permissions,
        "icon": "🧪",
        "color": "#9334e6",
    }
    with open(os.path.join(PKG_DIR, "manifest.json"), "w") as f:
        json.dump(manifest, f, ensure_ascii=False)
    with open(os.path.join(PKG_DIR, "index.html"), "w") as f:
        f.write(INDEX_HTML)
    with zipfile.ZipFile(PKG_ZIP, "w", zipfile.ZIP_DEFLATED) as z:
        z.write(os.path.join(PKG_DIR, "manifest.json"), "testapp/manifest.json")
        z.write(os.path.join(PKG_DIR, "index.html"), "testapp/index.html")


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
                result = msg["result"].get("result", {})
                if "exceptionDetails" in msg["result"]:
                    raise RuntimeError(str(msg["result"]["exceptionDetails"])[:400])
                return result.get("value")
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


def api(path, token="master", method="GET", body=None):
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
        with urllib.request.urlopen(req, data=data, timeout=10) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"{}")


def registry_app(app_id):
    _, reg = api("/api/apps", token=None)
    for a in reg["apps"]:
        if a["id"] == app_id:
            return a
    return None


def launcher_eval(expr):
    return evaluate(ws_for("base://launcher"), expr)


def open_launcher():
    send_cmd({"type": "new_tab"})
    wait_for("launcher cards", lambda: launcher_eval(
        "document.querySelectorAll('.card').length") or None)
    time.sleep(0.6)


def click_card(name):
    ok = launcher_eval(
        "[...document.querySelectorAll('.card')]"
        f".find(c => c.innerText.includes({json.dumps(name)}))?.click(); 'ok'")
    assert ok == "ok"


def main():
    wait_for("chrome target", lambda: ws_for("base://shell"))
    # Clean slate for reruns.
    if registry_app("testapp"):
        api("/api/apps/testapp/uninstall", method="POST", body={"delete_data": True})

    # 1. Registry: per-app origins, builtin approved.
    for app_id in ("bitable", "notes", "todo"):
        info = wait_for(f"registry {app_id}", lambda: registry_app(app_id))
        assert info["entry_url"] == f"http://{app_id}.localhost:8787/", info
        assert info["approval_state"] == "approved", info
        assert not info["pending_permissions"], info
    print("registry per-app origins + builtin approved ok")

    # 2. Apex shared-origin mount redirects, never serves a token.
    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *a, **k):
            return None
    opener = urllib.request.build_opener(NoRedirect)
    try:
        opener.open(ORIGIN + "/apps/notes/", timeout=5)
        raise AssertionError("apex /apps/notes/ should redirect")
    except urllib.error.HTTPError as e:
        assert e.code == 302, e.code
        assert e.headers["Location"] == "http://notes.localhost:8787/", e.headers
    print("apex redirect ok")

    # 3. Notes + bitable on different origins; cross-origin read blocked.
    open_launcher()
    click_card("笔记")
    # Target URL flickers to '' during navigation commit; read the
    # origin through wait_for like the bitable check below.
    notes_origin = wait_for("notes tab", lambda: evaluate(
        ws_for("http://notes.localhost:8787/"), "location.origin"))
    assert notes_origin == "http://notes.localhost:8787", notes_origin
    send_cmd({"type": "new_tab", "url": "http://bitable.localhost:8787/"})
    wait_for("bitable tab", lambda: ws_for("http://bitable.localhost:8787/"))
    bitable_origin = wait_for("bitable token", lambda: evaluate(
        ws_for("http://bitable.localhost:8787/"),
        "window.__JM_APP__ && location.origin"))
    assert bitable_origin == "http://bitable.localhost:8787", bitable_origin
    leak = evaluate(
        ws_for("http://notes.localhost:8787/"),
        "fetch('http://bitable.localhost:8787/').then(r => r.text())"
        ".then(t => 'LEAK:' + t.includes('__JM_APP__'))"
        ".catch(e => 'BLOCKED')")
    assert leak == "BLOCKED", leak
    print("different origins + cross-origin token read blocked ok")

    # 4. Import test app zip from the launcher -> pending approval.
    make_package("0.1.0", ["data.collections"])
    open_launcher()
    launcher_eval(
        f"document.getElementById('install-path').value = {json.dumps(PKG_ZIP)};"
        "document.getElementById('install-btn').click(); 'ok'")
    info = wait_for("testapp pending", lambda: (
        registry_app("testapp") or {}).get("approval_state") == "pending"
        and registry_app("testapp"))
    assert info["pending_permissions"] == ["data.collections"], info
    assert info["source"] == "user", info
    wait_for("pending card", lambda: launcher_eval(
        "document.body.innerText.includes('待批准权限')"))
    click_card("测试应用")
    wait_for("approval dialog", lambda: launcher_eval(
        "document.getElementById('dialog').innerText.includes('请求权限')"))
    shot("23-app-approval.png")
    launcher_eval("document.getElementById('dlg-approve').click(); 'ok'")
    wait_for("testapp approved", lambda: (
        registry_app("testapp") or {}).get("approval_state") == "approved")
    print("import + approval ok")

    # 5. Open it: data writes work, undeclared kv is 403.
    wait_for("approved card", lambda: launcher_eval(
        "document.body.innerText.includes('测试应用')"))
    time.sleep(0.8)
    click_card("测试应用")
    wait_for("testapp tab", lambda: ws_for("http://testapp.localhost:8787/"))
    out = wait_for("testapp data", lambda: (
        lambda t: t if t and "docs=" in t else None)(
        evaluate(ws_for("http://testapp.localhost:8787/"),
                 "document.getElementById('out').textContent")))
    assert "origin=http://testapp.localhost:8787" in out, out
    assert "docs=1" in out and "kvStatus=403" in out, out
    print("approved app data ok, undeclared permission 403:", out)
    shot("24-testapp-origin.png")

    # 6. v2 adds data.kv: pending until re-approved (403 -> 200).
    make_package("0.2.0", ["data.collections", "data.kv"])
    open_launcher()
    launcher_eval(
        f"document.getElementById('install-path').value = {json.dumps(PKG_ZIP)};"
        "document.getElementById('install-btn').click(); 'ok'")
    info = wait_for("testapp partial", lambda: (
        registry_app("testapp") or {}).get("approval_state") == "partial"
        and registry_app("testapp"))
    assert info["pending_permissions"] == ["data.kv"], info
    assert info["approved_permissions"] == ["data.collections"], info
    evaluate(ws_for("http://testapp.localhost:8787/"), "location.reload(); 'ok'")
    out = wait_for("kv still 403", lambda: (
        lambda t: t if t and "kvStatus=" in t else None)(
        evaluate(ws_for("http://testapp.localhost:8787/"),
                 "document.getElementById('out').textContent")))
    assert "kvStatus=403" in out, out
    wait_for("partial card", lambda: launcher_eval(
        "document.body.innerText.includes('有新权限待批准')"))
    launcher_eval(
        "[...document.querySelectorAll('.card')]"
        ".find(c => c.innerText.includes('测试应用'))"
        ".querySelector('button[data-act=approve]').click(); 'ok'")
    wait_for("re-approval dialog", lambda: launcher_eval(
        "document.getElementById('dialog').innerText.includes('data.kv')"))
    launcher_eval("document.getElementById('dlg-approve').click(); 'ok'")
    wait_for("testapp re-approved", lambda: (
        registry_app("testapp") or {}).get("approval_state") == "approved")
    evaluate(ws_for("http://testapp.localhost:8787/"), "location.reload(); 'ok'")
    out = wait_for("kv 200 after approval", lambda: (
        lambda t: t if t and "kvStatus=200" in t else None)(
        evaluate(ws_for("http://testapp.localhost:8787/"),
                 "document.getElementById('out').textContent")))
    print("permission expansion re-approval ok:", out)

    # 7. Uninstall keeping data -> reinstall + approve -> data intact.
    open_launcher()
    wait_for("testapp card", lambda: launcher_eval(
        "document.body.innerText.includes('测试应用')"))
    launcher_eval(
        "[...document.querySelectorAll('.card')]"
        ".find(c => c.innerText.includes('测试应用'))"
        ".querySelector('button[data-act=uninstall]').click(); 'ok'")
    wait_for("uninstall dialog", lambda: launcher_eval(
        "document.getElementById('dialog').innerText.includes('卸载')"))
    launcher_eval("document.getElementById('dlg-keep').click(); 'ok'")
    wait_for("testapp uninstalled", lambda: registry_app("testapp") is None)
    launcher_eval(
        f"document.getElementById('install-path').value = {json.dumps(PKG_ZIP)};"
        "document.getElementById('install-btn').click(); 'ok'")
    wait_for("testapp pending again", lambda: (
        registry_app("testapp") or {}).get("approval_state") == "pending")
    status, _ = api("/api/apps/testapp/approve", method="POST", body={})
    assert status == 200, status
    send_cmd({"type": "new_tab", "url": "http://testapp.localhost:8787/"})
    wait_for("testapp tab again", lambda: ws_for("http://testapp.localhost:8787/"))
    out = wait_for("data retained", lambda: (
        lambda t: t if t and "保留数据验证" in t else None)(
        evaluate(ws_for("http://testapp.localhost:8787/"),
                 "document.getElementById('out').textContent")))
    print("uninstall-keep-data + reinstall ok:", out)

    # Cleanup so reruns start clean.
    api("/api/apps/testapp/uninstall", method="POST", body={"delete_data": True})
    print("ALL OK")


if __name__ == "__main__":
    main()
