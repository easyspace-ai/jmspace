#!/usr/bin/env python3
"""Drive the conversational Agent sidebar + multi-step plans.

Assumes (same harness as verify_agent.py):
  - shell under Xvfb :99 with --remote-debugging-port=9222
  - test page at http://127.0.0.1:8899/agent_test_page.html
  - daemon on 127.0.0.1:8787 with AI gateway -> scripts/mock_llm.py
  - $JM_DATA_DIR holds the daemon master token

Flow: chip -> deterministic 2-step plan -> cancel (no fork) ->
free-text instruction -> LLM plan + stream narration -> one
confirm runs extract->save-to-fork -> merge via API -> readback
-> failing plan stops at step 1 -> fix page -> retry succeeds ->
conversation history retained. Screenshot via ffmpeg x11grab.
"""
import json
import os
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, "scripts")
from verify_agent import (  # noqa: E402
    PAGE, DATA_DIR, evaluate, page_eval, send_cmd, sidebar_eval, wait_for, ws_for,
)


def stream_text():
    return sidebar_eval("document.getElementById('result').innerText") or ""


def master_api(method, path, body=None):
    token = open(os.path.join(DATA_DIR, "master-token")).read().strip()
    req = urllib.request.Request(
        "http://127.0.0.1:8787" + path, method=method,
        data=json.dumps(body or {}).encode() if method != "GET" else None,
        headers={"Authorization": f"Bearer {token}",
                 "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        return json.load(r)


def shot(name):
    subprocess.run(
        ["ffmpeg", "-y", "-loglevel", "error", "-f", "x11grab",
         "-video_size", "1400x950", "-i", ":99", "-frames:v", "1",
         f"docs/screenshots/{name}"], check=True)
    print(f"screenshot docs/screenshots/{name}")


def main():
    wait_for("chrome target", lambda: ws_for("base://shell"))
    send_cmd({"type": "navigate", "input": PAGE})
    wait_for("test page target", lambda: ws_for(PAGE))
    wait_for("page loaded", lambda: page_eval(
        "document.readyState === 'complete' && !!document.querySelector('table')"))
    # Sidebar state is pushed even while hidden; visibility is
    # what matters (hidden view has zero width).
    width = sidebar_eval("window.innerWidth") or 0
    if width < 100:
        send_cmd({"type": "toggle_sidebar"})
        wait_for("sidebar visible",
                 lambda: (sidebar_eval("window.innerWidth") or 0) >= 100)
    wait_for("sidebar context", lambda: PAGE in (
        sidebar_eval("document.getElementById('tab-url').textContent") or ""))
    print("ok: context card follows tab")

    forks_before = len(master_api(
        "GET", "/api/forks?project=bitable&status=open")["forks"])

    # 1) Chip -> deterministic plan -> cancel: nothing executes.
    sidebar_eval("document.querySelector('[data-chip^=\"提取表格并存入\"]').click(); 'ok'")
    text = wait_for("plan confirm", lambda: stream_text()
                    if "计划共 2 步" in stream_text() else None)
    assert "写操作" in text and "数据分叉" in text, text
    sidebar_eval("document.getElementById('plan-confirm-no').click(); 'ok'")
    wait_for("cancelled", lambda: "已取消" in stream_text())
    forks_now = len(master_api(
        "GET", "/api/forks?project=bitable&status=open")["forks"])
    assert forks_now == forks_before, "cancelled plan still wrote a fork"
    print("ok: chip plan listed both steps, cancel wrote nothing")

    # 2) Free text -> LLM plan + stream narration -> one confirm
    #    runs extract -> save (fork), progress + completion shown.
    sidebar_eval(
        "document.getElementById('instruction').value='把这页数据存入多维表格';"
        "document.getElementById('send').click(); 'ok'")
    text = wait_for("llm plan confirm", lambda: stream_text()
                    if stream_text().count("计划共 2 步") >= 2 else None)
    assert "本地分段渲染" not in text, "local segmented label should be gone"
    assert "AI 规划了 2 步" in text, "streamed plan summary missing"
    sidebar_eval(
        "var b=document.querySelectorAll('#plan-confirm-yes');"
        "b[b.length-1].click(); 'ok'")
    text = wait_for("plan done", lambda: stream_text()
                    if "计划完成（2 步）" in stream_text() else None)
    assert "已提取 1 张表" in text and "已写入数据分叉" in text, text
    print("ok: LLM plan ran extract->save under one confirmation")

    forks = master_api("GET", "/api/forks?project=bitable&status=open")["forks"]
    assert len(forks) == forks_before + 1, forks
    merged = master_api("POST", f"/api/forks/{forks[0]['id']}/merge",
                        {"strategy": "fail"})
    assert merged["applied"] == 1, merged
    docs = master_api(
        "GET", "/api/projects/bitable/collections/bases")["documents"]
    agent_docs = [d for d in docs if str(d.get("id", "")).startswith("base-agent-")]
    assert agent_docs, "merged agent base not readable"
    names = [r["values"][agent_docs[-1]["tables"][0]["fields"][0]["id"]]
             for r in agent_docs[-1]["tables"][0]["records"]]
    assert names == ["苹果", "香蕉", "橙子"], names
    print(f"ok: fork merged after review, records={names}")

    # 3) Failing plan stops at step 1; fix the page; retry resumes.
    sidebar_eval(
        "document.getElementById('instruction').value='填写不存在的输入框然后提取表格';"
        "document.getElementById('send').click(); 'ok'")
    wait_for("fail plan confirm", lambda:
             stream_text().count("计划共 2 步") >= 3)
    sidebar_eval(
        "var b=document.querySelectorAll('#plan-confirm-yes');"
        "b[b.length-1].click(); 'ok'")
    text = wait_for("step failed", lambda: stream_text()
                    if "第 1 步失败" in stream_text() else None)
    assert "后续步骤未执行" in text, text
    print("ok: chain stopped at failed step")
    page_eval(
        "var i=document.createElement('input');i.id='late-input';"
        "document.body.appendChild(i);'added'")
    sidebar_eval("document.getElementById('plan-retry').click(); 'ok'")
    wait_for("retry done", lambda:
             stream_text().count("计划完成（2 步）") >= 2)
    assert page_eval("document.getElementById('late-input').value") == "重试成功"
    print("ok: retry from failed step completed the chain")

    # 4) Conversation history retained (nothing replaced).
    text = stream_text()
    for needle in ["提取表格并存入多维表格", "把这页数据存入多维表格",
                   "已取消", "已写入数据分叉", "第 1 步失败"]:
        assert needle in text, f"history lost: {needle}"
    print("ok: conversation history retained")
    shot("49-agent-plan.png")
    print("ALL AGENT PLAN CHECKS PASSED")


if __name__ == "__main__":
    main()
