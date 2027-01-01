#!/usr/bin/env python3
"""Verify the packaged build first-run experience (0.2.0).

Assumes: shell launched from the extracted package dir under Xvfb
with --remote-debugging-port=9222, a clean HOME (so the data dir
is $HOME/.local/share/jmspace), and mock_llm.py on port 11499.

phase1: launcher shows 3 built-in apps + v0.2.0 + data dir ->
open notes/bitable/todo on their own origins -> todo reminder
job synced (proves functions/ shipped in the package) -> create
a note -> settings page AI form save (ai.json 0600, key not in
page) -> Console login + overview -> store page renders ->
sidebar natural instruction through the gateway.
phase2 (after shell restart, same HOME): note + AI config persist.
"""
import json
import os
import stat
import sys
import time
import urllib.request

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
HOME = os.environ["JM_PKG_HOME"]
DATA_DIR = os.path.join(HOME, ".local/share/jmspace")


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


def wait_for(desc, fn, timeout=40):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = fn()
            if last:
                return last
        except Exception as e:  # noqa: BLE001
            last = e
        time.sleep(0.5)
    raise RuntimeError(f"timeout waiting for {desc}: {last}")


def page_text(prefix):
    return evaluate(ws_for(prefix), "document.body.innerText") or ""


def master_token():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return f.read().strip()


def phase1():
    text = wait_for("launcher cards", lambda: page_text("base://launcher")
                    if "多维表格" in page_text("base://launcher") else None)
    for name in ("笔记", "多维表格", "待办"):
        assert name in text, f"launcher missing {name}: {text[:300]}"
    assert DATA_DIR in text, f"data dir not shown: {text[-600:]}"
    assert "v0.2.0" in text, f"version 0.2.0 not shown: {text[-600:]}"
    print("launcher: 3 apps + v0.2.0 + data dir OK")

    for app, marker in (("bitable", "bitable.localhost"),
                        ("todo", "todo.localhost"),
                        ("notes", "notes.localhost")):
        send_cmd({"type": "open_app", "app": app})
        wait_for(f"{app} tab", lambda m=marker: ws_for(f"http://{m}:8787/"))
        body = wait_for(f"{app} body", lambda m=marker: evaluate(
            ws_for(f"http://{m}:8787/"), "document.body.innerText.length") or None)
        assert body > 0
        print(f"{app}: opened on own origin, rendered {body} chars")

    # todo's reminder schedule only syncs if functions/ shipped.
    def reminder_job():
        req = urllib.request.Request(
            "http://127.0.0.1:8787/api/jobs",
            headers={"Authorization": f"Bearer {master_token()}"})
        with urllib.request.urlopen(req, timeout=5) as r:
            jobs = json.load(r).get("jobs", [])
        return jobs if any("reminder" in json.dumps(j) for j in jobs) else None
    wait_for("todo reminder job", reminder_job)
    print("todo: reminder-check job synced (functions/ packaged)")

    ws = ws_for("http://notes.localhost:8787/")
    evaluate(ws, "document.getElementById('new-note').click(); 'ok'")
    wait_for("editor", lambda: evaluate(ws, """
      document.getElementById('editor').style.display === 'flex' &&
      document.getElementById('save-state').textContent.indexOf('已保存') >= 0
    """) or None)
    evaluate(ws, """
      (function(){var t=document.getElementById('title');
        t.value='打包验证笔记'; t.dispatchEvent(new Event('input',{bubbles:true}));
        var b=document.getElementById('body');
        b.value='干净 HOME 首次运行写入，重启后应仍在。';
        b.dispatchEvent(new Event('input',{bubbles:true})); return 'ok'})()""")
    wait_for("note saved", lambda: "已保存" in (evaluate(
        ws, "document.getElementById('save-state').textContent") or "") or None)
    print("notes: created + auto-saved")

    # Settings page AI form (moved off the launcher in slice 1x).
    send_cmd({"type": "new_tab", "url": "base://settings"})
    wait_for("settings ai state", lambda: "AI 模型未配置" in page_text("base://settings") or None)
    ws = ws_for("base://settings")
    evaluate(ws, """
      (function(){
        document.getElementById('ai-base-url').value='http://127.0.0.1:11499/v1';
        document.getElementById('ai-model').value='mock-1';
        document.getElementById('ai-api-key').value='sk-package-test';
        document.getElementById('ai-save').click(); return 'ok'})()""")
    wait_for("ai configured", lambda: "AI 模型已配置" in page_text("base://settings") or None)
    page = evaluate(ws, "document.documentElement.outerHTML")
    assert "sk-package-test" not in page, "api key leaked into settings page"
    ai_json = os.path.join(DATA_DIR, "ai.json")
    mode = stat.S_IMODE(os.stat(ai_json).st_mode)
    assert mode == 0o600, oct(mode)
    saved = json.load(open(ai_json))
    assert saved["model"] == "mock-1" and saved["api_key"] == "sk-package-test", saved
    print("settings: ai.json written 0600, configured shown, key not in page")

    # Console (daemon-hosted) login + overview from the package.
    evaluate(ws, "document.getElementById('open-console').click(); 'ok'")
    wait_for("console tab", lambda: ws_for("http://127.0.0.1:8787/console"))
    cws = ws_for("http://127.0.0.1:8787/console")
    wait_for("console login", lambda: evaluate(
        cws, "!!document.getElementById('login-token')") or None)
    evaluate(cws, "document.getElementById('login-token').value = %s;"
                  "document.getElementById('login-btn').click(); 'ok'"
             % json.dumps(master_token()))
    wait_for("console overview", lambda: evaluate(
        cws, "document.getElementById('app-view').style.display === 'block'") or None)
    ctext = page_text("http://127.0.0.1:8787/console")
    assert "0.2.0" in ctext, f"console version not 0.2.0: {ctext[:400]}"
    print("console: login + overview OK, version 0.2.0")

    # Store page renders the curated catalog.
    send_cmd({"type": "new_tab", "url": "base://store"})
    stext = wait_for("store catalog", lambda: page_text("base://store")
                     if len(page_text("base://store")) > 100 else None)
    print("store: catalog rendered", len(stext), "chars")

    # Sidebar natural instruction through the gateway (mock).
    test_page = os.environ.get(
        "JM_TEST_PAGE_URL", "http://127.0.0.1:8899/agent_test_page.html")
    send_cmd({"type": "new_tab", "url": test_page})
    wait_for("test page", lambda: ws_for(test_page))
    time.sleep(2)
    send_cmd({"type": "toggle_sidebar"})
    time.sleep(1)
    ws = ws_for("base://sidebar")
    evaluate(ws, """
      (function(){var i=document.getElementById('instruction');
        i.value='提取表格';
        document.getElementById('send').click(); return 'ok'})()""")
    result = wait_for("sidebar result", lambda: (
        lambda t: t if t and "苹果" in t else None)(
        evaluate(ws, "document.getElementById('result').innerText")))
    print("sidebar extract result:", result[:120].replace("\n", " / "))
    print("phase1 PASS")


def phase2():
    text = wait_for("launcher", lambda: page_text("base://launcher")
                    if "多维表格" in page_text("base://launcher") else None)
    assert "v0.2.0" in text
    send_cmd({"type": "new_tab", "url": "base://settings"})
    wait_for("ai still configured",
             lambda: "AI 模型已配置" in page_text("base://settings") or None)
    send_cmd({"type": "open_app", "app": "notes"})
    ws = wait_for("notes tab", lambda: ws_for("http://notes.localhost:8787/"))
    body = wait_for("note persists", lambda: (
        lambda t: t if "打包验证笔记" in t else None)(
        evaluate(ws, "document.body.innerText")))
    assert "打包验证笔记" in body
    print("phase2 PASS: note + AI config survive restart")


if __name__ == "__main__":
    {"phase1": phase1, "phase2": phase2}[sys.argv[1]]()
