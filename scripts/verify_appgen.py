#!/usr/bin/env python3
"""Drive AI app creation end to end through the real shell UI.

Assumes:
  - shell running under Xvfb :99 with --remote-debugging-port=9222,
    daemon auto-spawned by the shell with JM_DATA_DIR=$JM_DATA_DIR
  - daemon AI config points at scripts/mock_llm.py (CRM generator)

Flow: sidebar instruction 帮我做一个 CRM -> draft preview tab ->
enter a customer in preview -> confirm save -> registry/launcher
card -> kill + restart daemon, data still there -> 改一下加上搜索
-> v2 preview -> save -> search present, customer retained ->
rollback -> v1 again, data retained. Plus auth negatives:
generate without token 401, with app token 403.
"""
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
ORIGIN = "http://127.0.0.1:8787"
DATA_DIR = os.environ.get("JM_DATA_DIR", "/tmp/jm-appgen-data")


def targets():
    with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json/list", timeout=5) as r:
        return [t for t in json.load(r) if t.get("type") == "page"]


def evaluate(ws_url, expr):
    sock = ws_connect(ws_url)
    ws_send(sock, json.dumps({
        "id": 1, "method": "Runtime.evaluate",
        "params": {"expression": expr, "returnByValue": True},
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


def sidebar_eval(expr):
    return evaluate(ws_for("base://sidebar"), expr)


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


def result_text():
    return sidebar_eval("document.getElementById('result').innerText") or ""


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


def api(path, token=None, method="GET", body=None):
    req = urllib.request.Request(ORIGIN + path, method=method)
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


def instruction(text):
    sidebar_eval(
        "document.getElementById('instruction').value = %s;"
        "document.getElementById('send').click(); 'ok'" % json.dumps(text))


def main():
    wait_for("chrome target", lambda: ws_for("base://shell"))
    send_cmd({"type": "toggle_sidebar"})
    wait_for("sidebar", lambda: ws_for("base://sidebar"))

    # Auth negatives first: generate is master-only.
    status, _ = api("/api/apps/generate", method="POST", body={"prompt": "x"})
    assert status == 401, f"generate without token: {status}"
    print("ok: generate without token -> 401")

    # 1. Create via sidebar instruction.
    instruction("帮我做一个 CRM")
    wait_for("draft confirm", lambda: "保存到启动器" in result_text())
    assert "客户管理 CRM" in result_text(), result_text()
    wait_for("preview tab", lambda: ws_for("http://draft-"))
    print("ok: draft generated, preview tab opened, not yet saved")
    status, reg = api("/api/apps")
    assert not any(a["id"] == "crm" for a in reg["apps"]), "draft leaked into registry"
    print("ok: draft not in registry before confirmation")

    # 2. Enter a customer in the preview (data lands in crm project).
    preview = lambda expr: evaluate(ws_for("http://draft-"), expr)  # noqa: E731
    wait_for("preview form", lambda: preview("!!document.getElementById('add-btn')"))
    preview(
        "document.getElementById('cust-name').value='张三';"
        "document.getElementById('cust-phone').value='13800000000';"
        "document.getElementById('cust-company').value='示例公司';"
        "document.getElementById('add-btn').click(); 'ok'")
    wait_for("customer in preview list",
             lambda: "张三" in (preview("document.getElementById('list').innerText") or ""))
    print("ok: customer entered in preview")
    shot("20-ai-app-preview.png")

    # App token must not generate/install.
    token = preview("window.__JM_APP__ && window.__JM_APP__.token")
    assert token, "preview token not injected"
    status, _ = api("/api/apps/generate", token=token, method="POST",
                    body={"prompt": "x"})
    assert status == 403, f"generate with app token: {status}"
    print("ok: generate with app token -> 403")

    # 3. Confirm save.
    sidebar_eval("[...document.querySelectorAll('.draft-save:not([disabled])')].pop().click(); 'ok'")
    wait_for("installed", lambda: "已保存" in result_text())
    status, reg = api("/api/apps")
    crm = [a for a in reg["apps"] if a["id"] == "crm"]
    assert crm and crm[0]["source"] == "ai" and crm[0]["built"], reg
    assert crm[0]["approval_state"] == "approved", crm  # sidebar confirm = approval
    assert crm[0]["entry_url"] == "http://crm.localhost:8787/", crm
    print(f"ok: installed to registry source=ai version={crm[0]['version']}")
    wait_for("app tab", lambda: ws_for("http://crm.localhost:8787/"))
    app = lambda expr: evaluate(ws_for("http://crm.localhost:8787/"), expr)  # noqa: E731
    wait_for("customer in installed app",
             lambda: "张三" in (app("document.body.innerText") or ""))
    print("ok: preview data carried into installed app")
    shot("21-ai-app-installed.png")

    # Launcher card.
    send_cmd({"type": "new_tab", "url": None})
    wait_for("launcher card", lambda: "客户管理 CRM" in (
        evaluate(ws_for("base://launcher"), "document.body.innerText") or ""))
    launcher_text = evaluate(ws_for("base://launcher"), "document.body.innerText")
    assert "AI 生成" in launcher_text, launcher_text
    print("ok: launcher card with AI 生成 badge")

    # 4. Restart daemon; app + data survive.
    subprocess.run(["pkill", "-f", "jm-daemon"], check=False)
    time.sleep(1)
    env = dict(os.environ)
    env.setdefault("JM_AI_BASE_URL", "http://127.0.0.1:11499/v1")
    env.setdefault("JM_AI_MODEL", "mock-1")
    env.setdefault("JM_AI_API_KEY", "test-key")
    proc = subprocess.Popen(
        ["target/debug/jm-daemon", "--addr", "127.0.0.1:8787",
         "--data-dir", DATA_DIR, "--apps-dir", "apps"],
        env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_for("daemon health", lambda: api("/health")[0] == 200)
        status, reg = api("/api/apps")
        assert any(a["id"] == "crm" for a in reg["apps"]), "crm lost after restart"
        status, docs = api("/api/projects/crm/collections/customers",
                           token=master_token())
        names = [d.get("name") for d in docs["documents"]]
        assert "张三" in names, f"customer lost after restart: {names}"
        print("ok: app + data survive daemon restart")

        # Project isolation: notes token cannot read crm data.
        # Notes index (with its token) is only served on its own
        # origin; fetch it via Host routing on the loopback socket.
        req = urllib.request.Request(ORIGIN + "/")
        req.add_header("Host", "notes.localhost:8787")
        with urllib.request.urlopen(req, timeout=5) as r:
            notes_html = r.read().decode()
        m = re.search(r'token:"([^"]+)"', notes_html)
        assert m, "notes token not found"
        status, _ = api("/api/projects/crm/collections/customers", token=m.group(1))
        assert status == 403, f"cross-project read: {status}"
        print("ok: cross-project data access -> 403")

        # 5. Revise: open crm, say 改一下加上搜索和备注.
        send_cmd({"type": "navigate", "input": "http://crm.localhost:8787/"})
        wait_for("crm active", lambda: "客户管理" in (
            app("document.body.innerText") or ""))
        time.sleep(1)  # let shell state follow the tab
        instruction("改一下，加上搜索和备注")
        # "修订版" alone also matches the in-progress line
        # (AI 正在生成修订版…) while the v1 draft card above still
        # shows 保存到启动器; wait for the v2 draft itself.
        wait_for("v2 draft", lambda: "v0.1.1" in result_text()
                 and "保存到启动器" in result_text())
        sidebar_eval("[...document.querySelectorAll('.draft-save:not([disabled])')].pop().click(); 'ok'")
        wait_for("v2 installed", lambda: "已保存" in result_text()
                 and "回滚上一版" in result_text())
        wait_for("search in v2", lambda: app("!!document.getElementById('search')"))
        wait_for("customer retained in v2",
                 lambda: "张三" in (app("document.body.innerText") or ""))
        print("ok: revised to v0.1.1 with search, data retained")
        shot("22-ai-app-revised.png")

        # 6. Rollback to v1; data retained.
        sidebar_eval("[...document.querySelectorAll('.app-rollback:not([disabled])')].pop().click(); 'ok'")
        wait_for("rolled back", lambda: "已回滚" in result_text())
        status, reg = api("/api/apps")
        crm = [a for a in reg["apps"] if a["id"] == "crm"][0]
        assert crm["version"] == "0.1.0", crm
        status, docs = api("/api/projects/crm/collections/customers",
                           token=master_token())
        assert "张三" in [d.get("name") for d in docs["documents"]]
        print("ok: rollback to v0.1.0, data retained")
    finally:
        proc.terminate()
    print("ALL APPGEN CHECKS PASSED")


if __name__ == "__main__":
    main()
