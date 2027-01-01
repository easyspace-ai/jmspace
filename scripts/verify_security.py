#!/usr/bin/env python3
"""Verify the security hardening layer (security.rs, slice 25).

Starts jm-daemon on scratch dirs and asserts:
  - security headers on API/console/app responses; CSP on app
    HTML (builtin) and stricter CSP kept on Console
  - CORS: no Access-Control-* by default / for non-whitelisted
    origins; exact-whitelist origin gets ACAO + preflight 204
  - request-body caps: >4MiB JSON -> 413, file upload route
    allows 5MiB, backup import route is not capped at 4MiB
  - path traversal: file id ../ and ..\\ forms rejected;
    static hosting cannot serve ./functions/* or manifest.json
  - audit log: AI config change is recorded (source=console)
  - rate limiting per dimension (separate daemon instances with
    tiny budgets): IP, project, credential each yield 429 +
    Retry-After

Run after `cargo build -p jm-daemon`.
"""
import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target/debug/jm-daemon")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


class Daemon:
    def __init__(self, port, env_extra=None, apps_dir=None):
        self.port = port
        self.origin = f"http://127.0.0.1:{port}"
        self.data_dir = tempfile.mkdtemp(prefix="jm-sec-data-")
        self.apps_dir = apps_dir or tempfile.mkdtemp(prefix="jm-sec-apps-")
        env = dict(os.environ, **(env_extra or {}))
        self.proc = subprocess.Popen(
            [BIN, "--addr", f"127.0.0.1:{port}", "--data-dir", self.data_dir,
             "--apps-dir", self.apps_dir, "--single-domain",
             "--cors-origins", "https://sdk.example.com"],
            env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):
            try:
                self.http("GET", "/health")
                break
            except Exception:
                time.sleep(0.1)
        with open(os.path.join(self.data_dir, "master-token")) as f:
            self.master = f.read().strip()

    def stop(self):
        self.proc.terminate()
        self.proc.wait(timeout=5)
        shutil.rmtree(self.data_dir, ignore_errors=True)

    def http(self, method, path, body=None, headers=None, raw=None, host=None):
        data = raw if raw is not None else (
            json.dumps(body).encode() if body is not None else None)
        req = urllib.request.Request(self.origin + path, method=method, data=data)
        for k, v in (headers or {}).items():
            req.add_header(k, v)
        if host:
            req.add_header("Host", host)
        if data is not None and not (headers or {}).get("Content-Type"):
            req.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                return resp.status, {k.title(): v for k, v in resp.headers.items()}, resp.read()
        except urllib.error.HTTPError as e:
            return e.code, {k.title(): v for k, v in e.headers.items()}, e.read()

    def auth(self):
        return {"Authorization": f"Bearer {self.master}"}


def make_test_app(apps_dir):
    app = os.path.join(apps_dir, "testapp")
    os.makedirs(os.path.join(app, "functions"))
    with open(os.path.join(app, "manifest.json"), "w") as f:
        json.dump({"id": "testapp", "name": "T", "version": "0.1.0",
                   "entry": "index.html", "static": True,
                   "permissions": ["data.kv", "files"]}, f)
    with open(os.path.join(app, "index.html"), "w") as f:
        f.write("<!doctype html><html><head><title>T</title></head>"
                "<body>hi<script>1</script></body></html>")
    with open(os.path.join(app, "functions", "secret.js"), "w") as f:
        f.write("// SECRET_SOURCE")


def main():
    apps_dir = tempfile.mkdtemp(prefix="jm-sec-apps-")
    make_test_app(apps_dir)
    d = Daemon(18791, apps_dir=apps_dir)
    try:
        # --- security headers ---
        status, h, _ = d.http("GET", "/health")
        check(status == 200, "health 200")
        check(h.get("X-Content-Type-Options") == "nosniff", "nosniff header")
        check(h.get("Referrer-Policy") == "no-referrer", "referrer-policy header")
        check("camera=()" in h.get("Permissions-Policy", ""), "permissions-policy header")
        check(h.get("X-Frame-Options") == "SAMEORIGIN", "frame options SAMEORIGIN")
        check("Access-Control-Allow-Origin" not in h, "no CORS header without Origin")

        status, h, _ = d.http("GET", "/console")
        check(status == 200 and "frame-ancestors 'none'" in h.get("Content-Security-Policy", ""),
              "console keeps strict CSP")
        check(h.get("X-Frame-Options") == "DENY", "console frame DENY")

        status, h, body = d.http("GET", "/apps/testapp/")
        csp = h.get("Content-Security-Policy", "")
        check(status == 200 and "default-src 'self'" in csp and "connect-src 'self'" in csp,
              f"app HTML gets same-origin CSP ({csp[:60]}...)")

        # --- static hosting traversal / source leak ---
        for path in ["/apps/testapp/functions/secret.js",
                     "/apps/testapp/./functions/secret.js",
                     "/apps/testapp/functions//secret.js",
                     "/apps/testapp/manifest.json",
                     "/apps/testapp/./manifest.json",
                     "/apps/testapp/../testapp/functions/secret.js"]:
            status, _, body = d.http("GET", path)
            check(b"SECRET_SOURCE" not in body and status in (400, 404),
                  f"static leak blocked: {path} -> {status}")

        # --- CORS ---
        status, h, _ = d.http("GET", "/api/apps",
                              headers={"Origin": "https://evil.example.com"})
        check("Access-Control-Allow-Origin" not in h,
              "non-whitelisted origin gets no ACAO")
        status, h, _ = d.http("GET", "/api/apps",
                              headers={"Origin": "https://sdk.example.com"})
        check(h.get("Access-Control-Allow-Origin") == "https://sdk.example.com",
              "whitelisted origin gets exact ACAO")
        check("Access-Control-Allow-Credentials" not in h,
              "credentials never allowed cross-origin")
        status, h, _ = d.http("OPTIONS", "/api/projects/testapp/kv", headers={
            "Origin": "https://sdk.example.com",
            "Access-Control-Request-Method": "PUT",
            "Access-Control-Request-Headers": "authorization, content-type"})
        check(status == 204
              and h.get("Access-Control-Allow-Origin") == "https://sdk.example.com"
              and "PUT" in h.get("Access-Control-Allow-Methods", ""),
              "whitelisted preflight 204")
        status, h, _ = d.http("OPTIONS", "/api/projects/testapp/kv", headers={
            "Origin": "https://evil.example.com",
            "Access-Control-Request-Method": "PUT"})
        check("Access-Control-Allow-Origin" not in h,
              "evil preflight gets no ACAO")

        # --- body caps ---
        big = b'{"value":"' + b"x" * (5 * 1024 * 1024) + b'"}'
        status, _, _ = d.http("PUT", "/api/projects/testapp/kv/big",
                              raw=big, headers=d.auth())
        check(status == 413, f">4MiB JSON body rejected 413 (got {status})")
        payload = base64.b64encode(b"y" * (5 * 1024 * 1024)).decode()
        status, _, _ = d.http("POST", "/api/projects/testapp/files",
                              body={"name": "big.bin",
                                    "data": f"data:application/octet-stream;base64,{payload}"},
                              headers=d.auth())
        check(status == 201, f"5MiB file upload allowed by route cap (got {status})")
        status, _, _ = d.http("POST", "/api/projects/testapp/backups/import",
                              raw=b"z" * (5 * 1024 * 1024),
                              headers={**d.auth(), "Content-Type": "application/octet-stream"})
        check(status != 413, f"backup import not capped at 4MiB (got {status})")

        # --- file id traversal ---
        for fid in ["..%2f..%2fmaster-token", "..%5c..%5cmaster-token",
                    "%2e%2e%2fmaster-token", "C%3a%5cwindows%5cwin.ini"]:
            status, _, body = d.http(
                "GET", f"/api/projects/testapp/files/{fid}", headers=d.auth())
            check(status in (400, 404) and d.master.encode() not in body,
                  f"file id traversal blocked: {fid} -> {status}")

        # --- audit log for management op ---
        status, _, _ = d.http("POST", "/api/ai/config",
                              body={"base_url": "http://127.0.0.1:11434/v1",
                                    "model": "qwen2.5:7b", "api_key": ""},
                              headers=d.auth())
        check(status == 200, "ai config saved")
        found = False
        for _ in range(30):
            status, _, body = d.http(
                "GET", "/api/logs?source=console&limit=50", headers=d.auth())
            if "AI 模型配置已更新" in body.decode():
                found = True
                break
            time.sleep(0.2)
        check(found, "AI config change in audit log")
    finally:
        d.stop()

    # --- rate limiting, one dimension at a time ---
    cases = [
        ("IP", {"JM_RATE_LIMIT_IP_PER_MIN": "5",
                "JM_RATE_LIMIT_PROJECT_PER_MIN": "0",
                "JM_RATE_LIMIT_CREDENTIAL_PER_MIN": "0"},
         lambda d: d.http("GET", "/api/apps")),
        ("project", {"JM_RATE_LIMIT_IP_PER_MIN": "0",
                     "JM_RATE_LIMIT_PROJECT_PER_MIN": "3",
                     "JM_RATE_LIMIT_CREDENTIAL_PER_MIN": "0"},
         lambda d: d.http("GET", "/api/projects/testapp/kv", headers=d.auth())),
        ("credential", {"JM_RATE_LIMIT_IP_PER_MIN": "0",
                        "JM_RATE_LIMIT_PROJECT_PER_MIN": "0",
                        "JM_RATE_LIMIT_CREDENTIAL_PER_MIN": "3"},
         lambda d: d.http("GET", "/api/apps", headers=d.auth())),
    ]
    for i, (name, env, call) in enumerate(cases):
        d = Daemon(18792 + i, env_extra=env, apps_dir=apps_dir)
        try:
            statuses = []
            retry_after = None
            for _ in range(8):
                status, h, _ = call(d)
                statuses.append(status)
                retry_after = h.get("Retry-After") or retry_after
            check(429 in statuses, f"{name} rate limit triggers 429 ({statuses})")
            check(retry_after is not None, f"{name} 429 carries Retry-After")
        finally:
            d.stop()
    shutil.rmtree(apps_dir, ignore_errors=True)
    print("ALL SECURITY CHECKS PASSED")


if __name__ == "__main__":
    main()
