#!/usr/bin/env python3
"""Verify downloads + find-in-page + zoom in the real shell.

Assumes shell under Xvfb :99 with --remote-debugging-port=9222,
fresh JM_DATA_DIR, and JM_DOWNLOAD_DIR set (same value exported
to this script). Starts its own test HTTP server on 127.0.0.1:8898:
- /page.html   three "apple" matches + download links
- /report.txt  attachment download
- /slow.bin    slow drip download (for cancel)
"""
import json
import os
import subprocess
import sys
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
BASE = "http://127.0.0.1:8898"
DL_DIR = os.environ.get("JM_DOWNLOAD_DIR", "")

PAGE = """<!doctype html><html><head><title>Find Page</title></head><body>
<h1>apple one</h1><p>banana</p><p>apple two</p><p>cherry</p><p>apple three</p>
<a id="dl" href="/report.txt">download report</a>
<a id="slow" href="/slow.bin">download slow</a>
</body></html>"""


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/page.html":
            body = PAGE.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/report.txt":
            body = b"jmspace download payload\n" * 40
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header(
                "Content-Disposition", 'attachment; filename="report.txt"')
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/slow.bin":
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header(
                "Content-Disposition", 'attachment; filename="slow.bin"')
            self.send_header("Content-Length", str(1024 * 1024))
            self.end_headers()
            try:
                for _ in range(200):
                    self.wfile.write(b"x" * 1024)
                    self.wfile.flush()
                    time.sleep(0.2)
            except (BrokenPipeError, ConnectionResetError):
                pass
        else:
            self.send_response(404)
            self.end_headers()


def targets():
    with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json/list", timeout=5) as r:
        return [t for t in json.load(r) if t.get("type") == "page"]


def cdp(ws_url, method, params):
    sock = ws_connect(ws_url)
    ws_send(sock, json.dumps({"id": 1, "method": method, "params": params}))
    while True:
        msg = json.loads(ws_recv(sock))
        if msg.get("id") == 1:
            sock.close()
            return msg


def evaluate(ws_url, expr):
    msg = cdp(ws_url, "Runtime.evaluate",
              {"expression": expr, "returnByValue": True})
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


def wait_for(prefix, expr, timeout=12):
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
    assert DL_DIR, "JM_DOWNLOAD_DIR must be exported"
    server = ThreadingHTTPServer(("127.0.0.1", 8898), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()

    # --- download: click link, file lands, record completes ---
    send_cmd({"type": "navigate", "input": f"{BASE}/page.html"})
    wait_for(BASE, "document.title === 'Find Page'")
    ev(BASE, "document.getElementById('dl').click(); true")
    path = os.path.join(DL_DIR, "report.txt")
    deadline = time.time() + 12
    while time.time() < deadline and not os.path.exists(path):
        time.sleep(0.3)
    assert os.path.exists(path), f"downloaded file missing in {DL_DIR}: {os.listdir(DL_DIR)}"
    with open(path, "rb") as f:
        assert f.read() == b"jmspace download payload\n" * 40
    print("download file on disk ok")

    send_cmd({"type": "new_tab", "url": "base://downloads"})
    wait_for("base://downloads",
             "document.body.textContent.includes('report.txt')"
             " && document.body.textContent.includes('已完成')")
    assert DL_DIR in ev("base://downloads",
                        "document.getElementById('dir').textContent")
    print("downloads page complete record ok")
    shot("46-downloads.png")

    # --- slow download + cancel from the downloads page ---
    send_cmd({"type": "navigate", "input": f"{BASE}/page.html"})
    wait_for(BASE, "document.title === 'Find Page'")
    ev(BASE, "document.getElementById('slow').click(); true")
    wait_for("base://shell",
             "document.getElementById('dl-badge').style.display === 'block'")
    print("download badge visible")
    send_cmd({"type": "navigate", "input": "base://downloads"})
    wait_for("base://downloads",
             "document.querySelector('[data-cancel]') !== null")
    ev("base://downloads", "document.querySelector('[data-cancel]').click(); true")
    wait_for("base://downloads",
             "document.body.textContent.includes('已取消')")
    print("cancel download ok")

    # --- find in page via real Ctrl+F key event ---
    send_cmd({"type": "navigate", "input": f"{BASE}/page.html"})
    wait_for(BASE, "document.title === 'Find Page'")
    time.sleep(0.5)
    cdp(ws_for(BASE), "Input.dispatchKeyEvent", {
        "type": "rawKeyDown", "modifiers": 2, "key": "f", "code": "KeyF",
        "windowsVirtualKeyCode": 70, "nativeVirtualKeyCode": 70,
    })
    wait_for("base://shell",
             "document.getElementById('findbar').className === 'open'")
    print("Ctrl+F opened find bar")
    ev("base://shell",
       "var i=document.getElementById('find-input');i.value='apple';"
       "i.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("base://shell",
             "document.getElementById('find-count').textContent === '1 / 3'")
    print("find count 1/3")
    shot("47-find-bar.png")
    ev("base://shell",
       "document.getElementById('find-input').dispatchEvent("
       "new KeyboardEvent('keydown',{key:'Enter',bubbles:true}));true")
    wait_for("base://shell",
             "document.getElementById('find-count').textContent === '2 / 3'")
    ev("base://shell", "document.getElementById('find-next').click();true")
    wait_for("base://shell",
             "document.getElementById('find-count').textContent === '3 / 3'")
    ev("base://shell", "document.getElementById('find-prev').click();true")
    wait_for("base://shell",
             "document.getElementById('find-count').textContent === '2 / 3'")
    print("find next/prev ok")
    ev("base://shell",
       "var i=document.getElementById('find-input');i.value='zzzz';"
       "i.dispatchEvent(new Event('input',{bubbles:true}));true")
    wait_for("base://shell",
             "document.getElementById('find-count').textContent === '无结果'")
    ev("base://shell",
       "document.getElementById('find-input').dispatchEvent("
       "new KeyboardEvent('keydown',{key:'Escape',bubbles:true}));true")
    wait_for("base://shell",
             "document.getElementById('findbar').className === ''")
    print("find no-result + Esc close ok")

    # --- zoom: in x2 -> 125%, per-site memory, reset ---
    send_cmd({"type": "zoom", "action": "in"})
    send_cmd({"type": "zoom", "action": "in"})
    wait_for("base://shell",
             "document.getElementById('zoom').textContent === '125%'"
             " && document.getElementById('zoom').style.display === 'block'")
    dpr = ev(BASE, "window.devicePixelRatio")
    print(f"zoom 125% label, page devicePixelRatio={dpr}")
    assert dpr and dpr > 1.1, dpr
    shot("48-zoom.png")
    # Different host (localhost vs 127.0.0.1): back to 100%.
    send_cmd({"type": "navigate", "input": "http://localhost:8898/page.html"})
    wait_for("http://localhost:8898",
             "document.title === 'Find Page'")
    wait_for("base://shell",
             "document.getElementById('zoom').style.display === 'none'")
    print("other host zoom 100%")
    # Back to 127.0.0.1: 125% remembered.
    send_cmd({"type": "navigate", "input": f"{BASE}/page.html"})
    wait_for(BASE, "document.title === 'Find Page'")
    wait_for("base://shell",
             "document.getElementById('zoom').textContent === '125%'")
    print("per-site zoom memory ok")
    ev("base://shell", "document.getElementById('zoom').click();true")
    wait_for("base://shell",
             "document.getElementById('zoom').style.display === 'none'")
    print("zoom reset ok")

    # --- bridge authorization ---
    # Web page cannot zoom or clear downloads.
    send_cmd({"type": "zoom", "action": "in"})
    wait_for("base://shell",
             "document.getElementById('zoom').textContent === '110%'")
    ev(BASE, "console.log('__BASE_CMD__' + JSON.stringify("
             "{type:'zoom',action:'reset'})); true")
    ev(BASE, "console.log('__BASE_CMD__' + JSON.stringify("
             "{type:'clear_downloads'})); true")
    time.sleep(0.8)
    assert ev("base://shell",
              "document.getElementById('zoom').textContent") == "110%"
    # Launcher (wrong base page) cannot clear downloads either.
    send_cmd({"type": "new_tab", "url": "base://launcher"})
    wait_for("base://launcher", "document.body.textContent.length > 0")
    send_cmd({"type": "clear_downloads"}, prefix="base://launcher")
    time.sleep(0.8)
    send_cmd({"type": "navigate", "input": "base://downloads"})
    wait_for("base://downloads",
             "document.body.textContent.includes('report.txt')")
    print("bridge authorization ok (records + zoom intact)")

    # --- regression: launcher + history ---
    send_cmd({"type": "navigate", "input": "base://launcher"})
    wait_for("base://launcher",
             "document.body.textContent.includes('多维表格')"
             " || document.body.textContent.includes('笔记')")
    send_cmd({"type": "navigate", "input": "base://history"})
    wait_for("base://history",
             "document.body.textContent.includes('Find Page')")
    print("launcher + history regression ok")
    print("ALL PASS")


if __name__ == "__main__":
    main()
