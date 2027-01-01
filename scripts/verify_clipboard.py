#!/usr/bin/env python3
"""Verify edit shortcuts (copy/cut/paste/select-all/undo/redo) in the
real shell: address bar (chrome view), a web/APP page input + text
selection (content view), Agent sidebar input, Playground editor.

Assumes shell under Xvfb :99 with --remote-debugging-port=9222 and a
fresh JM_DATA_DIR (same harness as the other shell verify scripts).
Starts its own test HTTP server on 127.0.0.1:8897.

Keys go through CDP Input.dispatchKeyEvent rawKeyDown, which reaches
the CEF keyboard handler (same path as a native key press; proven by
verify_downloads_find_zoom Ctrl+F). Clipboard content is asserted by
round-trip: copy in one field, clear it, paste back and compare --
plus a cross-view paste (copy in page, paste into address bar), so
the system clipboard really is the carrier.
"""
import json
import sys
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, "scripts")
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

PORT = "9222"
BASE = "http://127.0.0.1:8897"
CTRL = 2
META = 4  # Cmd on macOS
SHIFT = 8

PAGE = """<!doctype html><html><head><title>Clipboard Page</title></head>
<body>
<p id="text">selectable page text jm-clip-42</p>
<input id="field" value="">
<textarea id="area"></textarea>
</body></html>"""


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        body = PAGE.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def targets():
    with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json/list",
                                timeout=5) as r:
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
    raise RuntimeError(f"target {prefix} not found: "
                       f"{[t['url'] for t in targets()]}")


def ev(prefix, expr):
    return evaluate(ws_for(prefix), expr)


def send_cmd(cmd, prefix="base://shell"):
    expr = "console.log('__BASE_CMD__' + %s); 'sent'" % json.dumps(
        json.dumps(cmd))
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
    raise AssertionError(f"wait_for {prefix} {expr!r} timed out")


KEYS = {  # letter -> (key, code, windowsVirtualKeyCode)
    "a": ("a", "KeyA", 65), "c": ("c", "KeyC", 67),
    "v": ("v", "KeyV", 86), "x": ("x", "KeyX", 88),
    "z": ("z", "KeyZ", 90), "y": ("y", "KeyY", 89),
}


def key(prefix, letter, modifiers):
    k, code, vk = KEYS[letter]
    cdp(ws_for(prefix), "Input.dispatchKeyEvent", {
        "type": "rawKeyDown", "modifiers": modifiers, "key": k,
        "code": code, "windowsVirtualKeyCode": vk,
        "nativeVirtualKeyCode": vk,
    })
    cdp(ws_for(prefix), "Input.dispatchKeyEvent", {
        "type": "keyUp", "modifiers": modifiers, "key": k,
        "code": code, "windowsVirtualKeyCode": vk,
        "nativeVirtualKeyCode": vk,
    })
    time.sleep(0.35)


def field_roundtrip(prefix, selector, text, modifiers, label):
    """select-all -> copy -> clear -> paste -> compare; cut; undo."""
    ev(prefix, f"var e=document.querySelector({selector!r});"
               f"e.focus();e.value={text!r};"
               f"e.setSelectionRange(0,0);true")
    key(prefix, "a", modifiers)
    sel = ev(prefix, f"var e=document.querySelector({selector!r});"
                     "[e.selectionStart,e.selectionEnd]")
    assert sel == [0, len(text)], f"{label} select-all: {sel}"
    key(prefix, "c", modifiers)
    ev(prefix, f"var e=document.querySelector({selector!r});"
               "e.value='';e.focus();true")
    key(prefix, "v", modifiers)
    got = ev(prefix, f"document.querySelector({selector!r}).value")
    assert got == text, f"{label} paste after copy: {got!r} != {text!r}"
    # Cut everything, then paste it back.
    key(prefix, "a", modifiers)
    key(prefix, "x", modifiers)
    got = ev(prefix, f"document.querySelector({selector!r}).value")
    assert got == "", f"{label} cut left {got!r}"
    key(prefix, "v", modifiers)
    got = ev(prefix, f"document.querySelector({selector!r}).value")
    assert got == text, f"{label} paste after cut: {got!r}"
    print(f"{label} select-all/copy/paste/cut ok")


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 8897), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        # --- content view: web/APP page input, Ctrl and Cmd ---
        send_cmd({"type": "navigate", "input": f"{BASE}/page.html"})
        wait_for(BASE, "document.title === 'Clipboard Page'")
        time.sleep(0.5)
        field_roundtrip(BASE, "#field", "hello-clip-123", CTRL,
                        "page input Ctrl")
        field_roundtrip(BASE, "#area", "cmd-clip-456", META,
                        "page textarea Cmd")

        # Undo/redo in the page input: paste, undo removes, redo restores.
        ev(BASE, "var e=document.getElementById('field');e.focus();"
                 "e.value='';true")
        key(BASE, "v", CTRL)  # clipboard holds cmd-clip-456
        got = ev(BASE, "document.getElementById('field').value")
        assert got == "cmd-clip-456", f"undo setup paste: {got!r}"
        key(BASE, "z", CTRL)
        got = ev(BASE, "document.getElementById('field').value")
        assert got == "", f"undo: {got!r}"
        key(BASE, "z", CTRL | SHIFT)
        got = ev(BASE, "document.getElementById('field').value")
        assert got == "cmd-clip-456", f"redo (Shift+Z): {got!r}"
        print("page input undo/redo ok")

        # Page text selection copy -> paste into the address bar
        # (cross-view, proves the system clipboard is the carrier).
        ev(BASE, "var r=document.createRange();"
                 "r.selectNodeContents(document.getElementById('text'));"
                 "var s=getSelection();s.removeAllRanges();s.addRange(r);"
                 "true")
        key(BASE, "c", CTRL)
        ev("base://shell",
           "var a=document.getElementById('address');a.focus();"
           "a.value='';true")
        key("base://shell", "v", CTRL)
        got = ev("base://shell", "document.getElementById('address').value")
        assert "jm-clip-42" in got, f"cross-view paste: {got!r}"
        print("page selection copy -> address bar paste ok")

        # --- chrome view: address bar round-trip, Ctrl and Cmd ---
        field_roundtrip("base://shell", "#address",
                        "example.com/clip-test", CTRL, "address bar Ctrl")
        field_roundtrip("base://shell", "#address",
                        "example.org/cmd-test", META, "address bar Cmd")

        # --- sidebar input ---
        send_cmd({"type": "toggle_sidebar"})
        wait_for("base://sidebar",
                 "document.getElementById('instruction') !== null")
        time.sleep(0.5)
        field_roundtrip("base://sidebar", "#instruction",
                        "sidebar-clip-789", CTRL, "sidebar Ctrl")
        send_cmd({"type": "toggle_sidebar"})

        # --- Playground editor ---
        send_cmd({"type": "new_tab", "url": "base://playground"})
        wait_for("base://playground",
                 "document.getElementById('code') !== null")
        time.sleep(0.5)
        field_roundtrip("base://playground", "#code",
                        "const clip = 'playground-1';", CTRL,
                        "playground Ctrl")
        field_roundtrip("base://playground", "#code",
                        "const clip2 = 'playground-2';", META,
                        "playground Cmd")

        print("VERIFY OK")
    finally:
        server.shutdown()


if __name__ == "__main__":
    main()
