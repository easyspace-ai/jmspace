#!/usr/bin/env python3
"""Verify AI gateway streaming + usage + profiles (slice 14).

Spawns scripts/mock_llm.py (streaming-capable) and jm-daemon on
scratch ports with a temp data dir, then asserts:
  - non-streaming chat still works and records usage
  - /api/ai/chat/stream: start/delta*/done order, deltas concat
    to the done content, upstream usage in the done frame
  - mid-stream upstream error arrives as `event: error`
  - client disconnect cancels the upstream stream (mock sees
    BrokenPipe) and usage records client_disconnected
  - named profiles: config save, default switch, app token may
    use the default profile but not an undeclared one (403)
  - Console usage summary aggregates the calls above
  - SDK base.ai.chatStream via node
"""
import json
import os
import re
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MOCK_PORT = 11514
DAEMON_PORT = 18814
BASE = f"http://127.0.0.1:{DAEMON_PORT}"


def free_port(port):
    with socket.socket() as s:
        return s.connect_ex(("127.0.0.1", port)) != 0


def http(method, path, body=None, token=None, headers=None, raw=False):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(BASE + path, data=data, method=method)
    req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            payload = r.read()
            return r.status, r.headers, payload if raw else json.loads(payload or b"{}")
    except urllib.error.HTTPError as e:
        payload = e.read()
        try:
            parsed = json.loads(payload or b"{}")
        except Exception:
            parsed = {"error": payload.decode(errors="replace")}
        return e.code, e.headers, payload if raw else parsed


def stream_events(path, body, token):
    req = urllib.request.Request(BASE + path, data=json.dumps(body).encode(), method="POST")
    req.add_header("Content-Type", "application/json")
    req.add_header("Authorization", f"Bearer {token}")
    events = []
    with urllib.request.urlopen(req, timeout=15) as r:
        assert r.headers.get_content_type() == "text/event-stream", r.headers
        event = None
        for line in r:
            line = line.decode().strip()
            if line.startswith("event:"):
                event = line[6:].strip()
            elif line.startswith("data:"):
                events.append((event, json.loads(line[5:].strip())))
    return events


def mock_last():
    with urllib.request.urlopen(f"http://127.0.0.1:{MOCK_PORT}/__last", timeout=5) as r:
        return json.load(r)


def main():
    assert free_port(MOCK_PORT) and free_port(DAEMON_PORT), "ports busy"
    data_dir = tempfile.mkdtemp(prefix="jm-ai-stream-")
    env = dict(os.environ)
    env.update({
        "JM_AI_BASE_URL": f"http://127.0.0.1:{MOCK_PORT}/v1",
        "JM_AI_MODEL": "mock-1",
        "JM_AI_API_KEY": "mock-key",
    })
    mock = subprocess.Popen(
        [sys.executable, os.path.join(ROOT, "scripts/mock_llm.py"), str(MOCK_PORT)],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{DAEMON_PORT}",
         "--data-dir", data_dir,
         "--apps-dir", os.path.join(ROOT, "apps")],
        env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(100):
            try:
                mock_last()
                if http("GET", "/health")[0] == 200:
                    break
            except Exception:
                time.sleep(0.1)
        token = open(os.path.join(data_dir, "master-token")).read().strip()
        msgs = [{"role": "user", "content": "你好"}]

        # Non-streaming regression + usage.
        status, _, body = http("POST", "/api/ai/chat", {"messages": msgs}, token)
        assert status == 200 and body["content"] == "mock 回复", body
        print("ok: non-streaming chat")

        # Streaming order + concat + upstream usage.
        events = stream_events("/api/ai/chat/stream", {"messages": msgs}, token)
        kinds = [e for e, _ in events]
        assert kinds[0] == "start" and kinds[-1] == "done", kinds
        assert all(k == "delta" for k in kinds[1:-1]) and len(kinds) > 3, kinds
        joined = "".join(d["delta"] for e, d in events if e == "delta")
        done = events[-1][1]
        assert joined == done["content"] == "mock 回复", (joined, done)
        assert done["usage"]["source"] == "upstream", done
        assert done["usage"]["total_tokens"] > 0, done
        assert mock_last()["stream"] is True
        print("ok: stream start/delta/done, concat matches, upstream usage")

        # Mid-stream error event.
        events = stream_events(
            "/api/ai/chat/stream",
            {"messages": [{"role": "user", "content": "请流式错误演示一下"}]}, token)
        assert events[-1][0] == "error" and "中途" in events[-1][1]["error"], events
        print("ok: mid-stream error event")

        # Client disconnect cancels upstream.
        req = urllib.request.Request(
            BASE + "/api/ai/chat/stream",
            data=json.dumps({"messages": [{"role": "user", "content": "慢速流"}]}).encode(),
            method="POST")
        req.add_header("Content-Type", "application/json")
        req.add_header("Authorization", f"Bearer {token}")
        resp = urllib.request.urlopen(req, timeout=15)
        seen = 0
        for line in resp:
            if line.startswith(b"data:") and b"chunk-" in line:
                seen += 1
                if seen >= 2:
                    break
        resp.close()
        cancelled = False
        for _ in range(50):
            if mock_last().get("stream_cancelled"):
                cancelled = True
                break
            time.sleep(0.1)
        assert cancelled, "mock never saw upstream cancellation"
        print("ok: client disconnect cancels upstream")

        # Profiles: add "cheap", make it default.
        status, _, cfg = http("POST", "/api/ai/config", {
            "base_url": f"http://127.0.0.1:{MOCK_PORT}/v1",
            "model": "mock-1", "api_key": "",
            "profiles": [{"name": "cheap",
                          "base_url": f"http://127.0.0.1:{MOCK_PORT}/v1",
                          "model": "mock-cheap", "api_key": "cheap-key"}],
            "default_profile": "cheap",
        }, token)
        assert status == 200, cfg
        assert cfg["default_profile"] == "cheap", cfg
        assert cfg["profiles"][0]["has_api_key"] and not cfg["profiles"][0]["api_key"], cfg
        status, _, st = http("GET", "/api/ai/status", token=token)
        assert st["default_profile"] == "cheap" and st["model"] == "mock-cheap", st
        assert set(st["profiles"]) == {"default", "cheap"}, st
        # Default now routes to cheap; explicit default profile still works for master.
        status, _, body = http("POST", "/api/ai/chat", {"messages": msgs}, token)
        assert status == 200 and body["model"] == "mock-cheap", body
        assert mock_last()["model"] == "mock-cheap"
        status, _, body = http(
            "POST", "/api/ai/chat", {"messages": msgs, "profile": "default"}, token)
        assert status == 200 and body["model"] == "mock-1", body
        status, _, body = http(
            "POST", "/api/ai/chat", {"messages": msgs, "profile": "nope"}, token)
        assert status == 400, body
        print("ok: profiles config/default switch/master selection")

        # App token: default profile (cheap) allowed, undeclared
        # non-default profile (default) forbidden.
        status, _, page = http("GET", "/", headers={"Host": f"bitable.localhost:{DAEMON_PORT}"},
                               raw=True)
        m = re.search(rb'token:"([^"]+)"', page)
        assert status == 200 and m, (status, page[:200])
        app_token = m.group(1).decode()
        status, _, body = http("POST", "/api/ai/chat", {"messages": msgs}, app_token)
        assert status == 200 and body["model"] == "mock-cheap", body
        status, _, body = http(
            "POST", "/api/ai/chat", {"messages": msgs, "profile": "default"}, app_token)
        assert status == 403 and "ai_profiles" in body["error"], body
        print("ok: app profile permission (default ok, undeclared 403)")

        # Usage rows + Console summary.
        db = sqlite3.connect(os.path.join(data_dir, "system.db"))
        rows = db.execute(
            "SELECT project, profile, model, stream, ok, error, usage_source "
            "FROM ai_usage ORDER BY id").fetchall()
        assert len(rows) >= 7, rows
        assert any(r[3] == 1 and r[4] == 1 and r[6] == "upstream" for r in rows), rows
        assert any(r[5] == "client_disconnected" for r in rows), rows
        assert any(r[0] == "bitable" and r[1] == "cheap" for r in rows), rows
        status, headers, login = http("POST", "/console/login", {"token": token})
        assert status == 200, login
        cookie = headers.get("Set-Cookie", "").split(";")[0]
        status, _, usage = http("GET", "/api/console/ai/usage", headers={"Cookie": cookie})
        assert status == 200, usage
        assert usage["totals"]["calls"] >= 7, usage
        assert any(r["key"] == "bitable" for r in usage["by_project"]), usage
        assert any("cheap" in r["key"] for r in usage["by_profile"]), usage
        assert usage["days"], usage
        print(f"ok: usage rows={len(rows)} console totals={usage['totals']}")

        # SDK chatStream via node.
        script = f"""
import {{ createClient }} from "{ROOT}/packages/sdk/src/index.js";
const base = createClient({{ baseUrl: "{BASE}", project: "bitable", token: "{token}" }});
let deltas = "";
const r = await base.ai.chatStream([{{role:"user",content:"你好"}}],
  {{ onDelta: (t) => {{ deltas += t; }} }});
if (r.content !== "mock 回复" || deltas !== r.content) {{
  console.error("bad stream", r, deltas); process.exit(1);
}}
console.log("sdk stream ok", r.model, r.profile, r.usage.source);
"""
        node = subprocess.run(["node", "--input-type=module", "-e", script],
                              capture_output=True, text=True, timeout=30)
        assert node.returncode == 0, node.stderr
        print("ok:", node.stdout.strip())
        print("ALL PASS")
    finally:
        daemon.terminate()
        mock.terminate()


if __name__ == "__main__":
    main()
