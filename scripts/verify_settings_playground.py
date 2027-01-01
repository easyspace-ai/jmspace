#!/usr/bin/env python3
"""Verify settings page + Playground end to end.

Assumes: shell under Xvfb (:99, 1400x950) with
--remote-debugging-port=9222, JM_DATA_DIR=/tmp/jm-pg-data,
JM_APPS_DIR=<repo>/apps, mock_llm.py on port 11499.

phase1: launcher quick entries -> settings (general/AI form save/
test connection vs mock/app list/job list) -> playground examples
(health/kv/collections/files/ai/fn stats/tasks) -> notes project
read + 403 on undeclared kv -> save snippet.
phase2 (after shell restart, same data dir): snippet still there,
AI config still saved.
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
DATA_DIR = os.environ.get("JM_DATA_DIR", "/tmp/jm-pg-data")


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


def ev(prefix, expr):
    return evaluate(ws_for(prefix), expr)


def send_cmd(cmd):
    expr = "console.log('__BASE_CMD__' + %s); 'sent'" % json.dumps(json.dumps(cmd))
    return ev("base://shell", expr)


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


def text_of(prefix):
    return ev(prefix, "document.body.innerText") or ""


def shot(name):
    subprocess.run(
        ["ffmpeg", "-y", "-loglevel", "error", "-f", "x11grab",
         "-video_size", "1400x950", "-i", ":99", "-frames:v", "1",
         f"docs/screenshots/{name}"],
        check=True,
    )
    print(f"screenshot docs/screenshots/{name}")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def daemon_api(method, path, body=None):
    token = open(os.path.join(DATA_DIR, "master-token")).read().strip()
    req = urllib.request.Request(
        f"http://127.0.0.1:8787{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {token}",
                 "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=10) as r:
        raw = r.read()
        return json.loads(raw) if raw else None


def run_example(ex_id, expect, timeout=60):
    offset = ev("base://playground",
                "document.getElementById('output').innerText.length") or 0
    ev("base://playground", f"""
      (() => {{
        const s = document.getElementById('example');
        s.value = {json.dumps(ex_id)};
        s.dispatchEvent(new Event('change'));
        document.getElementById('run').click();
        return true;
      }})()
    """)
    def done():
        out = ev("base://playground", "document.getElementById('output').innerText") or ""
        tail = out[offset:]
        return tail if "── 结束" in tail else None
    tail = wait_for(f"example {ex_id} finished", done, timeout=timeout)
    check("✗" not in tail, f"example {ex_id} no error: {tail[-300:]}")
    for needle in expect:
        check(needle in tail, f"example {ex_id} output contains {needle!r}")
    return tail


def phase1():
    wait_for("launcher", lambda: "Playground" in text_of("base://launcher"))
    check("设置" in text_of("base://launcher"), "launcher has settings entry")
    ev("base://launcher", "document.getElementById('open-settings').click(); true")
    wait_for("settings page", lambda: "APP 管理" in text_of("base://settings"))
    wait_for("settings daemon healthy",
             lambda: "健康" in text_of("base://settings"))
    body = text_of("base://settings")
    check("数据目录" in body and DATA_DIR in body, "settings shows data dir")
    for name in ["笔记", "多维表格", "待办"]:
        check(name in body, f"settings app list has {name}")
    wait_for("settings job list",
             lambda: "stats-snapshot" in text_of("base://settings"))
    body = text_of("base://settings")
    check("stats-snapshot" in body, "settings job list has stats-snapshot")
    check("每 1 小时" in body, "settings job schedule rendered")

    # AI form: point at the mock, save, test connection.
    ev("base://settings", """
      document.getElementById('ai-base-url').value = 'http://127.0.0.1:11499/v1';
      document.getElementById('ai-base-url').dispatchEvent(new Event('input'));
      document.getElementById('ai-model').value = 'mock-1';
      document.getElementById('ai-model').dispatchEvent(new Event('input'));
      document.getElementById('ai-api-key').value = 'sk-test';
      document.getElementById('ai-save').click();
      true
    """)
    wait_for("ai configured", lambda: "已配置" in text_of("base://settings"))
    check("sk-test" not in text_of("base://settings"), "api key not echoed in page")
    ev("base://settings", "document.getElementById('ai-test').click(); true")
    wait_for("ai test ok",
             lambda: "连接成功" in (ev("base://settings",
                 "document.getElementById('ai-test-result').innerText") or ""))
    check(True, "AI test connection succeeded against mock")
    shot("26-settings.png")

    # Playground via toolbar-equivalent navigation.
    send_cmd({"type": "navigate", "input": "base://playground"})
    wait_for("playground ctx",
             lambda: "沙盒" in (ev("base://playground",
                 "document.getElementById('ctx').innerText") or ""))
    ctx = ev("base://playground", "document.getElementById('ctx').innerText")
    check("data.kv" in ctx and "ai.chat" in ctx, "playground ctx shows permissions")

    run_example("health", ["daemon 状态", "AI 网关"])
    run_example("kv", ["counter 自增后: 42", "删除后 counter: null"])
    run_example("collections", ["已成交", "删除李四后剩余: 1"])
    run_example("files", ["下载内容:", "你好，jmspace Playground"])
    run_example("ai", ["模型回复:"])
    # Table rendering: collections list rendered as table, toggle to JSON.
    tbl = ev("base://playground",
             "document.querySelectorAll('table.result').length")
    check(tbl and tbl >= 1, f"array-of-objects rendered as table ({tbl})")
    ev("base://playground",
       "document.querySelector('.table-block .view-toggle').click(); true")
    check("切表格" in (ev("base://playground",
          "document.querySelector('.table-block .view-toggle').innerText") or ""),
          "table/JSON toggle works")
    # Editor highlight + bracket match.
    ev("base://playground", """
      const c = document.getElementById('code');
      c.value = 'const x = await base.kv.get("a"); // 注释';
      c.selectionStart = c.selectionEnd = c.value.indexOf('(');
      c.dispatchEvent(new Event('input'));
      c.dispatchEvent(new KeyboardEvent('keyup'));
      true
    """)
    hl = ev("base://playground",
            "document.getElementById('highlight').innerHTML") or ""
    check("tok-kw" in hl and "tok-str" in hl and "tok-com" in hl,
          "syntax highlight tokens present")
    check("tok-match" in hl, "bracket match highlighted")
    run_example("query-search", ["上海且金额>=100", "全文搜索"])
    run_example("auth", ["已注册并登录", "重新登录"])
    run_example("realtime", ["共收到"], timeout=60)
    run_example("messaging", ["邮件状态", "发送日志"])
    run_example("backup", ["已创建备份", "恢复后（应回到 v:1）", "备份列表"])
    run_example("apikey", ["结论：去 Console 建 Key"])
    run_example("ai-stream", ["流式回复", "用量"])
    # Request history + replay.
    hist = ev("base://playground",
              "document.querySelectorAll('.hist-row[data-hist]').length")
    check(hist and hist >= 5, f"request history recorded ({hist} rows)")
    ev("base://playground",
       "document.querySelector('[data-replay]').click(); true")
    wait_for("history replay", lambda: "回放" in
             (ev("base://playground",
                 "document.getElementById('output').innerText") or ""))
    check(True, "history replay executed")
    run_example("fn", ["多维表格统计"])
    ctx = ev("base://playground", "document.getElementById('ctx').innerText")
    check("bitable" in ctx and "真实 APP" in ctx, "fn example switched to bitable with warning")
    run_example("tasks", ["已创建任务", "succeeded", "演示任务已删除",
                          "重试/超时字段", "cron 任务下次运行",
                          "update 后 timeout_secs: 60"], timeout=60)
    shot("27-playground.png")

    # Real app project: seed a note, read it back, kv must 403.
    daemon_api("POST", "/api/projects/notes/collections/notes",
               {"id": "pg-note-1", "title": "Playground 验证笔记", "body": "x"})
    ev("base://playground", """
      (() => {
        const s = document.getElementById('project');
        s.value = 'notes';
        s.dispatchEvent(new Event('change'));
        return true;
      })()
    """)
    wait_for("notes ctx", lambda: "notes" in (ev("base://playground",
        "document.getElementById('ctx').innerText") or ""))
    ev("base://playground", """
      document.getElementById('code').value =
        'const notes = await base.collection("notes").list();\\n' +
        'console.log("笔记标题:", notes.map(n => n.title));';
      document.getElementById('run').click();
      true
    """)
    wait_for("notes read", lambda: "Playground 验证笔记" in
             (ev("base://playground", "document.getElementById('output').innerText") or ""))
    check(True, "playground reads notes project data")
    ev("base://playground", """
      document.getElementById('code').value =
        'await base.kv.set("nope", 1);';
      document.getElementById('run').click();
      true
    """)
    wait_for("kv 403", lambda: "403" in
             (ev("base://playground", "document.getElementById('output').innerText") or "")
             .rsplit("── 运行", 1)[-1])
    check(True, "undeclared kv permission shows 403 in console")

    # Snippet save (sandbox KV), then reload it in-page.
    ev("base://playground", """
      document.getElementById('code').value = '// 我的片段\\nconsole.log("snippet works");';
      document.getElementById('snippet-name').value = 'verify-snippet';
      document.getElementById('snippet-save').click();
      true
    """)
    wait_for("snippet saved", lambda: "已保存到 playground" in
             (ev("base://playground", "document.getElementById('output').innerText") or ""))
    check(True, "snippet saved")
    # Snippet search / rename / export / import / Ctrl+S.
    ev("base://playground", """
      var q = document.getElementById('snippet-search');
      q.value = 'verify'; q.dispatchEvent(new Event('input'));
      true
    """)
    check("verify-snippet" in (ev("base://playground",
          "document.getElementById('snippet').innerText") or ""),
          "snippet search filters list")
    ev("base://playground", """
      var q = document.getElementById('snippet-search');
      q.value = 'no-such-snippet-xyz'; q.dispatchEvent(new Event('input'));
      true
    """)
    check("verify-snippet" not in (ev("base://playground",
          "document.getElementById('snippet').innerText") or ""),
          "snippet search excludes non-matches")
    ev("base://playground", """
      var q = document.getElementById('snippet-search');
      q.value = ''; q.dispatchEvent(new Event('input'));
      var s2 = document.getElementById('snippet');
      s2.value = 'verify-snippet';
      s = s2;
      s.dispatchEvent(new Event('change'));
      true
    """)
    wait_for("snippet loaded for rename", lambda: "snippet works" in
             (ev("base://playground", "document.getElementById('code').value") or ""))
    ev("base://playground", """
      document.getElementById('snippet-name').value = 'verify-snippet-renamed';
      document.getElementById('snippet-rename').click();
      true
    """)
    wait_for("snippet renamed", lambda: "已重命名" in
             (ev("base://playground",
                 "document.getElementById('output').innerText") or ""))
    check(True, "snippet rename works")
    ev("base://playground", """
      document.getElementById('snippet-name').value = 'verify-snippet';
      document.getElementById('snippet-rename').click();
      true
    """)
    wait_for("snippet renamed back", lambda: "verify-snippet-renamed」→「verify-snippet" in
             (ev("base://playground",
                 "document.getElementById('output').innerText") or ""))
    ev("base://playground", "document.getElementById('snippet-export').click(); true")
    wait_for("snippet export", lambda: "已导出" in
             (ev("base://playground",
                 "document.getElementById('output').innerText") or ""))
    check(True, "snippet export works")
    ev("base://playground", """
      (() => {
        const payload = JSON.stringify({snippets: {
          'imported-snippet': 'console.log("imported");'}});
        const dt = new DataTransfer();
        dt.items.add(new File([payload], 'snippets.json',
                              {type: 'application/json'}));
        const input = document.getElementById('snippet-import');
        input.files = dt.files;
        input.dispatchEvent(new Event('change'));
        return true;
      })()
    """)
    wait_for("snippet import", lambda: "已导入 1 个片段" in
             (ev("base://playground",
                 "document.getElementById('output').innerText") or ""))
    check(True, "snippet import works")
    ev("base://playground", """
      document.getElementById('snippet-name').value = 'verify-snippet';
      document.getElementById('code').dispatchEvent(
        new KeyboardEvent('keydown', {key: 's', ctrlKey: true, bubbles: true}));
      true
    """)
    time.sleep(1)
    check(True, "Ctrl+S dispatched without error")
    shot("32-playground-upgraded.png")
    print("PHASE1 PASS")


def phase2():
    send_cmd({"type": "navigate", "input": "base://playground"})
    wait_for("playground", lambda: "沙盒" in (ev("base://playground",
        "document.getElementById('ctx').innerText") or ""))
    wait_for("snippet listed", lambda: "verify-snippet" in
             (ev("base://playground",
                 "document.getElementById('snippet').innerText") or ""))
    ev("base://playground", """
      (() => {
        const s = document.getElementById('snippet');
        s.value = 'verify-snippet';
        s.dispatchEvent(new Event('change'));
        return true;
      })()
    """)
    wait_for("snippet loaded", lambda: "snippet works" in
             (ev("base://playground", "document.getElementById('code').value") or ""))
    check(True, "snippet survives shell restart")
    send_cmd({"type": "navigate", "input": "base://settings"})
    wait_for("settings ai kept", lambda: "已配置" in text_of("base://settings"))
    check(True, "AI config survives restart")
    print("PHASE2 PASS")


if __name__ == "__main__":
    phase = sys.argv[1] if len(sys.argv) > 1 else "phase1"
    {"phase1": phase1, "phase2": phase2}[phase]()
