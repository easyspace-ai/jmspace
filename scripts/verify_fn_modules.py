#!/usr/bin/env python3
"""Verify JS function shared modules + streaming fetch (slice 23).

Starts only jm-daemon (scratch dirs) plus a local chunked HTTP
upstream, with scratch apps:
  - modapp: entry imports functions/lib/a.js (which imports
    ./b.js) and the lib/ shorthand; legacy script file alongside;
    /stream collects base.fetchStream chunks, /stream-cap hits
    maxBytes, /stream-host targets a non-allowlisted host
  - cycleapp: lib a<->b static import cycle
  - escapeapp: import "../secret.js" (traversal)
  - bareapp: import "lodash" (bare specifier)
  - bitable: real manifest+functions copied in (stats.js now
    imports lib/stats-lib.js) as regression
Asserts module values, chunk order/content, truncation flag,
allowlist/traversal/cycle rejections, lib hot reload, unified
function execution logs with duration_ms, bitable /fn/stats.

Run after `cargo build -p jm-daemon`.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18793
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-fnmod-data-")
APPS_DIR = tempfile.mkdtemp(prefix="jm-fnmod-apps-")
BODY = "0123456789中文XYZ".encode()


class Upstream(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(BODY)))
        self.end_headers()
        try:
            for i in range(0, len(BODY), 3):
                self.wfile.write(BODY[i:i + 3])
                self.wfile.flush()
                time.sleep(0.01)
        except (BrokenPipeError, ConnectionResetError):
            pass  # client truncated at maxBytes and hung up

    def log_message(self, *args):
        pass


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def http(method, path, body=None, headers=None):
    req = urllib.request.Request(
        ORIGIN + path,
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json", **(headers or {})},
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def master():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return {"Authorization": "Bearer " + f.read().strip()}


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def make_app(app_id, permissions, files, fetch_hosts=None):
    app = os.path.join(APPS_DIR, app_id)
    manifest = {
        "id": app_id, "name": app_id, "version": "0.1.0",
        "entry": "index.html", "static": True,
        "permissions": permissions,
    }
    if fetch_hosts:
        manifest["fetch_hosts"] = fetch_hosts
    write(os.path.join(app, "manifest.json"), json.dumps(manifest))
    write(os.path.join(app, "index.html"), f"<!doctype html><title>{app_id}</title>")
    for rel, text in files.items():
        write(os.path.join(app, "functions", rel), text)
    return app


def main():
    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
    up_port = upstream.server_address[1]
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    up = f"http://127.0.0.1:{up_port}/stream"

    modapp = make_app("modapp", ["functions"], {
        "main.js": (
            'import { add } from "./lib/a.js";\n'
            'import { mul } from "lib/b";\n'
            'base.route("GET", "/sum", () => ({ v: add(2, 3), m: mul(3, 4) }));\n'
            'base.route("GET", "/stream", () => {\n'
            '  const parts = [];\n'
            f'  const r = base.fetchStream("{up}", {{ chunkBytes: 4 }},'
            ' (t, i) => parts.push([i, t]));\n'
            '  return { ...r, text: parts.map(p => p[1]).join(""),'
            ' idx: parts.map(p => p[0]) };\n'
            '});\n'
            'base.route("GET", "/stream-cap", () => {\n'
            '  const parts = [];\n'
            f'  const r = base.fetchStream("{up}", {{ maxBytes: 5, chunkBytes: 4 }},'
            ' (t) => parts.push(t));\n'
            '  return { ...r, text: parts.join("") };\n'
            '});\n'
            'base.route("GET", "/stream-host", () =>\n'
            '  base.fetchStream("http://127.0.0.1:9/x", {}, () => {}));\n'
            'base.route("GET", "/fetch", () => base.fetch("' + up + '"));\n'
        ),
        "lib/a.js": 'import { mul } from "./b.js";\n'
                    'export const add = (a, b) => a + b + mul(0, 0);\n',
        "lib/b.js": 'export const mul = (a, b) => a * b;\n',
        # Legacy script file (no import/export) must keep working.
        "legacy.js": 'base.route("GET", "/legacy", () => ({ ok: true }));\n',
    }, fetch_hosts=[f"127.0.0.1:{up_port}"])
    make_app("cycleapp", ["functions"], {
        "main.js": 'import { a } from "./lib/a.js";\n'
                   'base.route("GET", "/x", () => ({ a }));\n',
        "lib/a.js": 'import { b } from "./b.js";\nexport const a = b + 1;\n',
        "lib/b.js": 'import { a } from "./a.js";\nexport const b = a + 1;\n',
    })
    make_app("escapeapp", ["functions"], {
        "main.js": 'import { s } from "../secret.js";\n'
                   'base.route("GET", "/x", () => ({ s }));\n',
    })
    write(os.path.join(APPS_DIR, "secret.js"), 'export const s = "leaked";\n')
    make_app("bareapp", ["functions"], {
        "main.js": 'import _ from "lodash";\n'
                   'base.route("GET", "/x", () => ({}));\n',
    })
    # Bitable regression: real manifest + functions (with lib/).
    bitable = os.path.join(APPS_DIR, "bitable")
    os.makedirs(bitable)
    shutil.copy(os.path.join(ROOT, "apps/bitable/manifest.json"), bitable)
    shutil.copytree(os.path.join(ROOT, "apps/bitable/functions"),
                    os.path.join(bitable, "functions"))

    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", APPS_DIR, "--single-domain",
         "--public-url", ORIGIN],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(50):
            try:
                if http("GET", "/health")[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.2)
        else:
            raise RuntimeError("daemon did not come up")
        m = master()

        status, body = http("GET", "/api/projects/modapp/fn/sum", headers=m)
        check(status == 200 and json.loads(body) == {"v": 5, "m": 12},
              f"multi-file import (relative + lib/ shorthand): {body!r}")
        status, body = http("GET", "/api/projects/modapp/fn/legacy", headers=m)
        check(status == 200, "legacy script entry still runs")

        status, body = http("GET", "/api/projects/modapp/fn/stream", headers=m)
        r = json.loads(body)
        check(status == 200 and r["text"].encode() == BODY
              and r["bytes"] == len(BODY) and not r["truncated"]
              and r["chunks"] >= 4 and r["idx"] == list(range(r["chunks"])),
              f"fetchStream chunks in order, full body: {r}")
        status, body = http("GET", "/api/projects/modapp/fn/stream-cap", headers=m)
        r = json.loads(body)
        check(status == 200 and r["truncated"] and r["bytes"] == 5
              and r["text"] == "01234",
              f"fetchStream maxBytes truncation: {r}")
        status, body = http("GET", "/api/projects/modapp/fn/fetch", headers=m)
        check(status == 200 and json.loads(body)["text"].encode() == BODY,
              "base.fetch unchanged")
        status, body = http("GET", "/api/projects/modapp/fn/stream-host", headers=m)
        check(status == 500 and b"fetch_hosts" in body,
              f"fetchStream allowlist rejection: {body!r}")

        status, body = http("GET", "/api/projects/cycleapp/fn/x", headers=m)
        check(status == 500 and b"circular module import" in body
              and b"lib/a.js" in body and b"lib/b.js" in body,
              f"cycle rejected with chain: {body!r}")
        status, body = http("GET", "/api/projects/escapeapp/fn/x", headers=m)
        check(status == 500 and b"escapes" in body and b"leaked" not in body,
              f"traversal rejected: {body!r}")
        status, body = http("GET", "/api/projects/bareapp/fn/x", headers=m)
        check(status == 500 and b"relative import" in body,
              f"bare specifier rejected: {body!r}")

        # Hot reload: edit lib (length change) -> next call sees it.
        write(os.path.join(modapp, "functions/lib/b.js"),
              'export const mul = (a, b) => a * b * 10; // v2\n')
        status, body = http("GET", "/api/projects/modapp/fn/sum", headers=m)
        check(status == 200 and json.loads(body)["m"] == 120,
              f"lib hot reload: {body!r}")

        # Bitable regression through its lib import.
        status, body = http("GET", "/api/projects/bitable/fn/stats", headers=m)
        r = json.loads(body)
        check(status == 200 and r["bases"] == 0 and r["records"] == 0,
              f"bitable /fn/stats via lib/stats-lib.js: {r}")
        status, _ = http("POST", "/api/projects/bitable/fn/inbound/nope",
                         {"values": {}})
        check(status == 404, "bitable inbound route still registered")

        # Unified execution logs with duration.
        rows = []
        for _ in range(25):
            status, body = http(
                "GET", "/api/logs?source=function&project=modapp&limit=100",
                headers=m)
            rows = json.loads(body).get("logs", json.loads(body)) \
                if status == 200 else []
            if any("duration_ms" in json.dumps(r) for r in rows):
                break
            time.sleep(0.2)
        hits = [r for r in rows if "/sum" in json.dumps(r)]
        check(bool(hits) and "duration_ms" in json.dumps(hits[0]),
              f"function execution log with duration: {hits[:1]}")
        print("ALL PASS")
    finally:
        daemon.terminate()
        try:
            out, _ = daemon.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            daemon.kill()
            out, _ = daemon.communicate()
        if daemon.returncode not in (0, -15):
            print(out[-2000:], file=sys.stderr)
        upstream.shutdown()


if __name__ == "__main__":
    main()
