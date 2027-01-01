#!/usr/bin/env python3
"""Verify redesigned launcher: search filter, keyboard selection,
recent-use ordering, health bar, quick entries.

Assumes shell running under Xvfb :99 with --remote-debugging-port=9222
and daemon auto-spawned (same setup as verify_install_origin.py).
"""
import json
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"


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


def ev(expr):
    return evaluate(ws_for("base://launcher"), expr)


def send_cmd(cmd):
    expr = "console.log('__BASE_CMD__' + %s); 'sent'" % json.dumps(json.dumps(cmd))
    return evaluate(ws_for("base://shell"), expr)


def wait_for(expr, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            if ev(expr):
                return True
        except Exception:
            pass
        time.sleep(0.3)
    raise AssertionError(f"timeout waiting for: {expr}")


def shot(name):
    subprocess.run(
        ["ffmpeg", "-y", "-loglevel", "error", "-f", "x11grab",
         "-video_size", "1400x950", "-i", ":99", "-frames:v", "1",
         f"docs/screenshots/{name}"],
        check=True,
    )
    print(f"screenshot {name}")


def main():
    ev("window.__s=document.getElementById('search');window.__s.value='';"
       "window.__s.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("document.querySelectorAll('#grid .card').length >= 3")
    health = ev("document.getElementById('health-text').textContent")
    assert "daemon" in health and "8787" in health, health
    assert "拉起" in health or "外部" in health or "远程" in health, health
    print("health bar:", health)
    for btn in ["open-console", "open-playground", "open-settings", "toggle-install"]:
        assert ev(f"!!document.getElementById('{btn}')"), btn
    badges = ev("[...document.querySelectorAll('.badge')].map(b=>b.textContent).join(',')")
    assert "内置" in badges, badges
    perms = ev("document.querySelector('.card .perms').textContent")
    assert perms.strip(), "permission summary empty"
    print("badges:", badges, "| perms:", perms)
    shot("39-launcher.png")

    # Search filter by name, then no-result empty state, then clear.
    ev("localStorage.removeItem('jm-launcher-recent');"
       "window.__s=document.getElementById('search');window.__s.focus();"
       "window.__s.value='笔记';window.__s.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("document.querySelectorAll('#grid .card').length === 1")
    name = ev("document.querySelector('#grid .card .name').textContent")
    assert "笔记" in name, name
    print("search 笔记 ->", name)
    shot("40-launcher-search.png")
    ev("window.__s=document.getElementById('search');"
       "window.__s.value='zzz-no-such-app';window.__s.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("document.querySelector('#grid .empty') !== null")
    assert "没有匹配" in ev("document.querySelector('#grid .empty').textContent")
    ev("window.__s=document.getElementById('search');window.__s.value='';"
       "window.__s.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("document.querySelectorAll('#grid .card').length >= 3")

    # Keyboard: ArrowDown selects first card, Enter opens it.
    ev("document.getElementById('search').focus();"
       "document.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowDown',bubbles:true}));true")
    wait_for("document.querySelector('.card.selected') !== null")
    first_id = ev("document.querySelector('.card.selected').dataset.appId")
    print("keyboard selected:", first_id)
    ev("document.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true}));true")
    time.sleep(1.5)
    urls = [t["url"] for t in targets()]
    assert any(first_id in u for u in urls), urls
    print("enter opened:", [u for u in urls if first_id in u])

    # Back to launcher: recent section lists the opened app first.
    send_cmd({"type": "navigate", "input": "base://launcher"})
    wait_for("document.querySelectorAll('#recent .chip').length >= 1")
    recent_first = ev("document.querySelector('#recent .chip').dataset.appId")
    assert recent_first == first_id, (recent_first, first_id)
    print("recent first:", recent_first)

    # Open a different app by clicking its card; recent order flips.
    other = ev("[...document.querySelectorAll('#grid .card')]"
               f".map(c=>c.dataset.appId).find(id=>id!=='{first_id}')")
    ev(f"document.querySelector('#grid .card[data-app-id=\"{other}\"]').click();true")
    time.sleep(1.5)
    send_cmd({"type": "navigate", "input": "base://launcher"})
    wait_for("document.querySelectorAll('#recent .chip').length >= 2")
    order = ev("[...document.querySelectorAll('#recent .chip')].map(c=>c.dataset.appId).join(',')")
    assert order.split(",")[:2] == [other, first_id], order
    print("recent order:", order)
    shot("41-launcher-recent.png")
    print("ALL PASS")


if __name__ == "__main__":
    main()
