#!/usr/bin/env python3
"""Drive the Agent sidebar end to end through the real shell UI.

Assumes:
  - shell running under Xvfb :99 with --remote-debugging-port=9222
  - test page served at http://127.0.0.1:8899/agent_test_page.html
    (python3 -m http.server 8899 --directory scripts)
  - daemon data dir at $JM_DATA_DIR (master token read for API checks)

Flow: navigate to test page -> open sidebar -> extract table ->
save to bitable -> API readback -> fill name -> click 登录 ->
assert page status -> screenshot tool -> instruction parse ->
unknown instruction hint -> security: page-injected bridge
commands had no effect. Screenshots via ffmpeg x11grab.
"""
import json
import os
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
PAGE = "http://127.0.0.1:8899/agent_test_page.html"
DATA_DIR = os.environ.get("JM_DATA_DIR", "/tmp/jm-agent-data")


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


def page_eval(expr):
    return evaluate(ws_for(PAGE), expr)


def wait_for(desc, fn, timeout=15):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = fn()
            if last:
                return last
        except Exception as e:  # target may not exist yet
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


def main():
    # Navigate active tab to the test page, open the sidebar.
    wait_for("chrome target", lambda: ws_for("base://shell"))
    send_cmd({"type": "navigate", "input": PAGE})
    wait_for("test page target", lambda: ws_for(PAGE))
    wait_for("page loaded", lambda: page_eval(
        "document.readyState === 'complete' && !!document.querySelector('table')"))
    send_cmd({"type": "toggle_sidebar"})
    time.sleep(1)

    # Security: the page itself fired __BASE_CMD__ toggle_sidebar +
    # agent screenshot on load. Sidebar must have been opened by us
    # exactly once (visible now) and no screenshot result present.
    ctx = wait_for("sidebar context", lambda: sidebar_eval(
        "document.getElementById('tab-url').textContent"))
    assert PAGE in ctx, f"sidebar context not following tab: {ctx}"
    assert "页面截图" not in result_text(), "page-injected agent command was honored!"
    print("ok: sidebar context follows tab; page bridge injection ignored")

    # Extract table via the real sidebar button.
    sidebar_eval("document.querySelector('[data-tool=extract_table]').click(); 'ok'")
    text = wait_for("extract table result",
                    lambda: result_text() if "苹果" in result_text() else None)
    assert "已提取 1 张表" in text and "香蕉" in text and "江西" in text, text
    print("ok: extract_table structured rows in sidebar")
    shot("13-agent-extract-table.png")

    # Save to bitable: lands in a data fork first (main untouched),
    # merge it via the fork API (what Console 分叉审查 does), then
    # read back through the daemon API.
    sidebar_eval("document.getElementById('save-bitable').click(); 'ok'")
    text = wait_for("save result",
                    lambda: result_text() if "已写入数据分叉" in result_text() else None)
    assert "3 条记录" in text, text
    token = open(os.path.join(DATA_DIR, "master-token")).read().strip()
    # Main must not contain the agent base yet; merge the open fork.
    def master_api(method, path, body=None):
        req = urllib.request.Request(
            "http://127.0.0.1:8787" + path, method=method,
            data=json.dumps(body or {}).encode() if method != "GET" else None,
            headers={"Authorization": f"Bearer {token}",
                     "Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=5) as r:
            return json.load(r)
    forks = master_api("GET", "/api/forks?project=bitable&status=open")["forks"]
    assert forks, "agent write did not create an open fork"
    merged = master_api("POST", f"/api/forks/{forks[0]['id']}/merge", {"strategy": "fail"})
    assert merged["applied"] == 1, merged
    print(f"ok: agent fork {forks[0]['id']} merged after review")
    req = urllib.request.Request(
        "http://127.0.0.1:8787/api/projects/bitable/collections/bases",
        headers={"Authorization": f"Bearer {token}"})
    with urllib.request.urlopen(req, timeout=5) as r:
        docs = json.load(r)["documents"]
    agent_docs = [d for d in docs if str(d.get("id", "")).startswith("base-agent-")]
    assert agent_docs, f"agent base not in daemon: {[d.get('id') for d in docs]}"
    doc = agent_docs[-1]
    table = doc["tables"][0]
    assert [f["name"] for f in table["fields"]] == ["名称", "价格", "产地"], table["fields"]
    assert len(table["records"]) == 3, table["records"]
    name_fid = table["fields"][0]["id"]
    names = [rec["values"][name_fid] for rec in table["records"]]
    assert names == ["苹果", "香蕉", "橙子"], names
    print(f"ok: saved to bitable, API readback base={doc['id']} records={names}")

    # Fill + click through sidebar inputs; assert page state change.
    sidebar_eval(
        "document.getElementById('fill-selector').value='#name';"
        "document.getElementById('fill-value').value='张三';"
        "document.getElementById('fill-btn').click(); 'ok'")
    wait_for("fill result", lambda: result_text() if "已填写" in result_text() else None)
    assert page_eval("document.getElementById('name').value") == "张三"
    sidebar_eval(
        "document.getElementById('click-text').value='登录';"
        "document.getElementById('click-btn').click(); 'ok'")
    wait_for("click result", lambda: result_text() if "已点击" in result_text() else None)
    status = wait_for("page status", lambda: page_eval(
        "document.getElementById('status').textContent"))
    assert status == "已登录：张三", status
    print("ok: fill + click really changed page state")

    # Screenshot tool renders an image in the sidebar.
    sidebar_eval("document.querySelector('[data-tool=screenshot]').click(); 'ok'")
    wait_for("screenshot img", lambda: sidebar_eval(
        "!!document.querySelector('#result img')"))
    print("ok: screenshot tool image in sidebar")
    shot("14-agent-sidebar.png")

    # Deterministic instruction parse + unknown instruction hint.
    sidebar_eval(
        "document.getElementById('instruction').value='提取链接';"
        "document.getElementById('send').click(); 'ok'")
    text = wait_for("links result",
                    lambda: result_text() if "个链接" in result_text() else None)
    assert "示例链接" in text, text
    sidebar_eval(
        "document.getElementById('instruction').value='帮我订机票';"
        "document.getElementById('send').click(); 'ok'")
    # Unknown instruction goes to the AI gateway: with the mock
    # model it is refused as unsupported; without a configured
    # model the gateway 503 explains how to configure it.
    text = wait_for("unknown instruction",
                    lambda: result_text() if ("不能订票" in result_text()
                                              or "尚未配置" in result_text()) else None)
    print("ok: instruction parser + AI gateway refusal")

    print("ALL AGENT CHECKS PASSED")


if __name__ == "__main__":
    main()
