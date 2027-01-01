#!/usr/bin/env python3
"""Verify history + bookmarks: recording, history page, address
suggestions with keyboard selection, star toggle, bookmarks page
(folder/edit/delete), delete/clear history, bridge authorization
(web page + wrong base page cannot read history).

Assumes shell under Xvfb :99 with --remote-debugging-port=9222,
fresh data dir, and a static server on 127.0.0.1:8899 serving
two titled pages (/alpha.html, /beta.html).
"""
import json
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
BASE = "http://127.0.0.1:8899"


def targets():
    with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json/list", timeout=5) as r:
        return [t for t in json.load(r) if t.get("type") == "page"]


def evaluate(ws_url, expr):
    sock = ws_connect(ws_url)
    ws_send(sock, json.dumps({
        "id": 1, "method": "Runtime.evaluate",
        "params": {"expression": expr, "returnByValue": True},
    }))
    while True:
        msg = json.loads(ws_recv(sock))
        if msg.get("id") == 1:
            sock.close()
            if "exceptionDetails" in msg["result"]:
                raise RuntimeError(str(msg["result"]["exceptionDetails"])[:400])
            return msg["result"].get("result", {}).get("value")


def ws_for(prefix):
    for t in targets():
        if t["url"].startswith(prefix):
            return t["webSocketDebuggerUrl"]
    raise RuntimeError(f"target {prefix} not found: {[t['url'] for t in targets()]}")


def ev(prefix, expr):
    return evaluate(ws_for(prefix), expr)


def send_cmd(cmd, prefix="base://shell"):
    expr = "console.log('__BASE_CMD__' + %s); 'sent'" % json.dumps(json.dumps(cmd))
    return ev(prefix, expr)


def wait_for(prefix, expr, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            if ev(prefix, expr):
                return True
        except Exception:
            pass
        time.sleep(0.3)
    raise AssertionError(f"timeout [{prefix}]: {expr}")


def shot(name):
    subprocess.run(
        ["ffmpeg", "-y", "-loglevel", "error", "-f", "x11grab",
         "-video_size", "1400x950", "-i", ":99", "-frames:v", "1",
         f"docs/screenshots/{name}"],
        check=True,
    )
    print(f"screenshot {name}")


def main():
    # Visit two web pages.
    send_cmd({"type": "navigate", "input": f"{BASE}/alpha.html"})
    wait_for(BASE, "document.title === 'Alpha Page'")
    time.sleep(0.6)
    send_cmd({"type": "navigate", "input": f"{BASE}/beta.html"})
    wait_for(BASE, "document.title === 'Beta Page'")
    time.sleep(0.6)

    # Star the beta page from chrome.
    ev("base://shell", "document.getElementById('star').click(); true")
    wait_for("base://shell",
             "document.getElementById('star').className.indexOf('on') >= 0")
    print("star on for beta")

    # History page: both entries, grouped under today, visit counts.
    send_cmd({"type": "new_tab", "url": "base://history"})
    wait_for("base://history", "document.querySelectorAll('.row').length === 2")
    text = ev("base://history", "document.getElementById('groups').textContent")
    assert "Alpha Page" in text and "Beta Page" in text, text
    assert "今天" in text and "访问 1 次" in text, text
    assert "base://" not in text, text
    print("history page ok")
    shot("43-history.png")

    # Search filter.
    ev("base://history",
       "var s=document.getElementById('search');s.value='alpha';"
       "s.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("base://history", "document.querySelectorAll('.row').length === 1")
    ev("base://history",
       "var s=document.getElementById('search');s.value='';"
       "s.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("base://history", "document.querySelectorAll('.row').length === 2")

    # Address-bar suggestions: type 'alp', dropdown shows alpha,
    # ArrowDown + Enter navigates there.
    ev("base://shell",
       "var a=document.getElementById('address');a.focus();a.value='alp';"
       "a.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("base://shell",
             "document.querySelectorAll('#suggest .sug').length >= 1")
    sug = ev("base://shell", "document.querySelector('#suggest .sug .u').textContent")
    assert "alpha.html" in sug, sug
    print("suggestion:", sug)
    shot("44-address-suggest.png")
    ev("base://shell",
       "document.getElementById('address').dispatchEvent("
       "new KeyboardEvent('keydown',{key:'ArrowDown',bubbles:true}));true")
    wait_for("base://shell", "document.querySelector('#suggest .sug.sel') !== null")
    ev("base://shell",
       "document.getElementById('address').dispatchEvent("
       "new KeyboardEvent('keydown',{key:'Enter',bubbles:true}));true")
    wait_for(BASE, "document.title === 'Alpha Page'")
    print("keyboard suggestion navigated to alpha")

    # Bookmarks page: beta present; add manual bookmark with folder,
    # edit it, then delete it.
    send_cmd({"type": "navigate", "input": "base://bookmarks"})
    wait_for("base://bookmarks", "document.querySelectorAll('.row').length === 1")
    text = ev("base://bookmarks", "document.getElementById('groups').textContent")
    assert "Beta Page" in text, text
    ev("base://bookmarks", "document.getElementById('toggle-add').click();"
       "document.getElementById('f-url').value='https://example.com/docs';"
       "document.getElementById('f-title').value='Example Docs';"
       "document.getElementById('f-folder').value='参考';"
       "document.getElementById('f-save').click();true")
    wait_for("base://bookmarks", "document.querySelectorAll('.row').length === 2")
    text = ev("base://bookmarks", "document.getElementById('groups').textContent")
    assert "参考" in text and "Example Docs" in text, text
    shot("45-bookmarks.png")
    ev("base://bookmarks",
       "[...document.querySelectorAll('[data-edit]')]"
       ".find(b=>b.closest('.row').textContent.includes('Example Docs')).click();"
       "document.getElementById('f-title').value='Example Docs v2';"
       "document.getElementById('f-save').click();true")
    wait_for("base://bookmarks",
             "document.getElementById('groups').textContent.includes('Example Docs v2')")
    ev("base://bookmarks",
       "[...document.querySelectorAll('[data-del]')]"
       ".find(b=>b.closest('.row').textContent.includes('Example Docs v2')).click();true")
    wait_for("base://bookmarks", "document.querySelectorAll('.row').length === 1")
    print("bookmarks add/edit/delete ok")

    # Bridge authorization: a web page and the launcher page must
    # not be able to clear history; history must survive both.
    send_cmd({"type": "navigate", "input": f"{BASE}/alpha.html"})
    wait_for(BASE, "document.title === 'Alpha Page'")
    ev(BASE, "console.log('__BASE_CMD__' + JSON.stringify({type:'clear_history'})); true")
    send_cmd({"type": "new_tab", "url": "base://settings"})
    wait_for("base://settings", "document.body.textContent.length > 0")
    send_cmd({"type": "clear_history"}, prefix="base://settings")
    time.sleep(0.8)
    send_cmd({"type": "navigate", "input": "base://history"})
    wait_for("base://history", "document.querySelectorAll('.row').length >= 2")
    print("bridge authorization ok (history intact)")

    # Delete one entry, then clear all (confirm stubbed).
    ev("base://history",
       "document.querySelector('[data-del]').click(); true")
    wait_for("base://history", "document.querySelectorAll('.row').length === 1")
    ev("base://history",
       "window.confirm=function(){return true};"
       "document.getElementById('clear').click(); true")
    wait_for("base://history", "document.querySelectorAll('.row').length === 0")
    text = ev("base://history", "document.body.textContent")
    assert "还没有历史记录" in text, text
    print("delete + clear ok")
    print("ALL PASS")


if __name__ == "__main__":
    main()
