#!/usr/bin/env python3
"""CDP probe for base-shell (S2 agent-operation proof, minimal).

Usage:
  1. Launch the shell with a debug port:
       ./target/bundle/base-shell --remote-debugging-port=9222 --url=https://example.com
  2. python3 scripts/cdp_probe.py [port]

Lists CDP targets, then evaluates JS in the first page target to extract
document.title and the first heading text, proving an agent can read and
drive the visible tab over CDP. No third-party deps (raw websocket client
is implemented inline, client frames masked per RFC 6455).
"""
import base64
import hashlib
import json
import os
import socket
import struct
import sys
import urllib.request


def ws_connect(url: str) -> socket.socket:
    # ws://127.0.0.1:9222/devtools/page/<id>
    rest = url[len("ws://"):]
    hostport, path = rest.split("/", 1)
    host, port = hostport.split(":")
    sock = socket.create_connection((host, int(port)), timeout=10)
    key = base64.b64encode(os.urandom(16)).decode()
    req = (
        f"GET /{path} HTTP/1.1\r\nHost: {hostport}\r\n"
        "Upgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    sock.sendall(req.encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            raise RuntimeError("websocket handshake failed")
        buf += chunk
    if b"101" not in buf.split(b"\r\n")[0]:
        raise RuntimeError(f"websocket handshake rejected: {buf[:200]!r}")
    return sock


def ws_send(sock: socket.socket, text: str) -> None:
    payload = text.encode()
    mask = os.urandom(4)
    header = bytearray([0x81])
    n = len(payload)
    if n < 126:
        header.append(0x80 | n)
    elif n < 65536:
        header.append(0x80 | 126)
        header += struct.pack(">H", n)
    else:
        header.append(0x80 | 127)
        header += struct.pack(">Q", n)
    header += mask
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    sock.sendall(bytes(header) + masked)


def ws_recv(sock: socket.socket) -> str:
    def read_exact(n: int) -> bytes:
        data = b""
        while len(data) < n:
            chunk = sock.recv(n - len(data))
            if not chunk:
                raise RuntimeError("websocket closed")
            data += chunk
        return data

    payload = b""
    while True:
        b0, b1 = read_exact(2)
        fin = b0 & 0x80
        length = b1 & 0x7F
        if length == 126:
            length = struct.unpack(">H", read_exact(2))[0]
        elif length == 127:
            length = struct.unpack(">Q", read_exact(8))[0]
        if b1 & 0x80:
            read_exact(4)
        payload += read_exact(length)
        if fin:
            return payload.decode("utf-8", "replace")


def main() -> int:
    port = sys.argv[1] if len(sys.argv) > 1 else "9222"
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list", timeout=5) as r:
        targets = json.load(r)
    pages = [t for t in targets if t.get("type") == "page"]
    print(f"CDP targets: {len(targets)} total, {len(pages)} pages")
    for t in pages:
        print(f"  - {t.get('title')!r} {t.get('url')}")
    if not pages:
        print("FAIL: no page targets")
        return 1

    # Prefer a real web page over base:// shell pages.
    page = next((t for t in pages if t["url"].startswith("http")), pages[0])
    sock = ws_connect(page["webSocketDebuggerUrl"])
    expr = (
        "JSON.stringify({title: document.title, url: location.href,"
        " h1: (document.querySelector('h1')||{}).textContent || null})"
    )
    ws_send(sock, json.dumps({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {"expression": expr, "returnByValue": True},
    }))
    while True:
        msg = json.loads(ws_recv(sock))
        if msg.get("id") == 1:
            value = msg["result"]["result"].get("value")
            print(f"Runtime.evaluate -> {value}")
            ok = bool(value and json.loads(value).get("title") is not None)
            print("CDP PROBE OK" if ok else "CDP PROBE FAILED")
            return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
