#!/usr/bin/env python3
"""Drive base-shell through CDP for screenshot verification.

Assumes the shell is running with --remote-debugging-port=9222 under Xvfb
display :99. Exercises: navigate to a real site, open a second tab,
toggle the Agent sidebar, open a launcher app placeholder.
Screenshots are taken with ffmpeg x11grab between steps.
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
            result = msg["result"].get("result", {})
            if "exceptionDetails" in msg["result"]:
                raise RuntimeError(str(msg["result"]["exceptionDetails"])[:400])
            return result.get("value")


def chrome_ws():
    for t in targets():
        if t["url"].startswith("base://shell"):
            return t["webSocketDebuggerUrl"]
    raise RuntimeError("chrome target not found")


def send_cmd(cmd):
    expr = "console.log('__BASE_CMD__' + %s); 'sent'" % json.dumps(json.dumps(cmd))
    return evaluate(chrome_ws(), expr)


def shot(name):
    subprocess.run(
        ["ffmpeg", "-y", "-loglevel", "error", "-f", "x11grab",
         "-video_size", "1400x950", "-i", ":99", "-frames:v", "1",
         f"docs/screenshots/{name}"],
        check=True,
    )
    print(f"screenshot {name}")


def page_urls():
    return [(t["title"], t["url"]) for t in targets()]


def main():
    print("initial:", page_urls())
    shot("01-launcher.png")

    send_cmd({"type": "navigate", "input": "example.com"})
    time.sleep(6)
    print("after navigate:", page_urls())
    shot("02-example-tab.png")

    send_cmd({"type": "new_tab"})
    time.sleep(3)
    print("after new_tab:", page_urls())
    shot("03-two-tabs.png")

    # Click the notes card in the launcher via its own bridge command path.
    send_cmd({"type": "open_app", "app": "notes"})
    time.sleep(3)
    print("after open_app notes:", page_urls())
    shot("04-app-placeholder.png")

    send_cmd({"type": "toggle_sidebar"})
    time.sleep(2)
    shot("05-sidebar.png")

    send_cmd({"type": "back"})
    time.sleep(3)
    print("after back:", page_urls())
    shot("06-back.png")

    urls = [u for _, u in page_urls()]
    assert any("example.com" in u for u in urls), "example.com tab missing"
    print("VERIFY OK")


if __name__ == "__main__":
    main()
