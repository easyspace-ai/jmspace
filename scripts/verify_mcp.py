#!/usr/bin/env python3
"""Verify MCP server + daemon approval queue end to end.

Self-contained: starts jm-daemon on a scratch port/data dir,
spawns jm-mcp over stdio JSON-RPC (the real MCP transport), and
drives: disabled refusal -> enable -> list_apps -> illegal submit
rejected -> CRM submit pending (not in registry) -> write_data
pending (data unchanged) -> create_task pending -> approve via
master API -> data read back, task listed, CRM installed with
source=mcp and usable (token injection + record write/read) ->
revise with added permission -> reject path -> audit log ->
disable refusal.

Run after `cargo build -p jm-daemon -p jm-mcp`.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18787
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-mcp-data-")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def master_api(method, path, body=None):
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        token = f.read().strip()
    req = urllib.request.Request(
        ORIGIN + path,
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {token}",
                 "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=10) as r:
        raw = r.read()
        return json.loads(raw) if raw else None


class McpClient:
    """Minimal MCP stdio client: newline-delimited JSON-RPC."""

    def __init__(self):
        self.proc = subprocess.Popen(
            [os.path.join(ROOT, "target/debug/jm-mcp"),
             "--data-dir", DATA_DIR, "--daemon-url", ORIGIN],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )
        self.next_id = 0

    def rpc(self, method, params=None):
        self.next_id += 1
        msg = {"jsonrpc": "2.0", "id": self.next_id, "method": method,
               "params": params or {}}
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"jm-mcp closed stdout on {method}")
        return json.loads(line)

    def notify(self, method):
        self.proc.stdin.write(json.dumps(
            {"jsonrpc": "2.0", "method": method}) + "\n")
        self.proc.stdin.flush()

    def tool(self, name, arguments=None):
        resp = self.rpc("tools/call", {"name": name,
                                       "arguments": arguments or {}})
        result = resp["result"]
        text = result["content"][0]["text"]
        parsed = None
        if not result.get("isError"):
            parsed = json.loads(text)
        return result.get("isError", False), text, parsed

    def close(self):
        self.proc.stdin.close()
        self.proc.wait(timeout=5)


def main():
    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}",
         "--data-dir", DATA_DIR,
         "--apps-dir", os.path.join(ROOT, "apps")],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(100):
            try:
                with urllib.request.urlopen(ORIGIN + "/health", timeout=2) as r:
                    if r.status == 200:
                        break
            except Exception:
                time.sleep(0.1)
        else:
            raise RuntimeError("daemon did not start")

        mcp = McpClient()
        try:
            resp = mcp.rpc("initialize", {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "verify_mcp", "version": "0"},
            })
            check(resp["result"]["serverInfo"]["name"] == "jmspace",
                  "initialize handshake")
            mcp.notify("notifications/initialized")
            resp = mcp.rpc("tools/list")
            names = [t["name"] for t in resp["result"]["tools"]]
            check(names == ["list_apps", "app_status", "submit_app",
                            "read_data", "write_data", "list_tasks",
                            "create_task"], f"tools/list = {names}")

            # Default off: every call refused with instructions.
            is_err, text, _ = mcp.tool("list_apps")
            check(is_err and "未开启" in text, "disabled MCP refuses list_apps")

            master_api("POST", "/api/mcp/config", {"enabled": True})
            is_err, _, apps = mcp.tool("list_apps")
            ids = [a["id"] for a in apps["apps"]]
            check(not is_err and {"notes", "bitable", "todo"} <= set(ids),
                  f"list_apps after enable: {ids}")

            with open(os.path.join(
                    ROOT, "skills/jmspace/examples/crm.html")) as f:
                crm_html = f.read()
            manifest = {"id": "crm", "name": "客户管理",
                        "description": "MCP 提交的 CRM", "icon": "🤝",
                        "color": "#1a73e8",
                        "permissions": ["data.collections"]}

            # Illegal code is rejected before the queue.
            evil = crm_html.replace(
                "</body>",
                '<script src="https://evil.example/x.js"></script></body>')
            is_err, text, _ = mcp.tool(
                "submit_app", {"manifest": manifest, "html": evil})
            check(is_err and "禁止" in text, "external-script submit rejected")
            is_err, text, _ = mcp.tool("submit_app", {
                "manifest": {**manifest, "permissions": ["functions"]},
                "html": crm_html})
            check(is_err and "不允许的权限" in text,
                  "functions permission submit rejected")

            # Valid submit -> pending, not installed, not in registry.
            is_err, _, submitted = mcp.tool(
                "submit_app", {"manifest": manifest, "html": crm_html})
            check(not is_err and submitted["status"] == "pending_approval",
                  "CRM submit pending approval")
            app_pending = submitted["pending_id"]
            registry = master_api("GET", "/api/apps")
            check(all(a["id"] != "crm" for a in registry["apps"]),
                  "pending CRM not in registry before approval")
            is_err, _, status = mcp.tool("app_status", {"app_id": "crm"})
            check(not status["installed"]
                  and len(status["pending_submissions"]) == 1,
                  "app_status shows pending submission")

            # write_data -> pending; data unchanged until approval.
            is_err, _, w = mcp.tool("write_data", {
                "project": "notes", "op": "kv_put",
                "key": "mcp-greeting", "value": {"from": "external-ai"}})
            check(not is_err and w["status"] == "pending_approval",
                  "write_data pending approval")
            write_pending = w["pending_id"]
            is_err, text, _ = mcp.tool("read_data", {
                "project": "notes", "kind": "kv", "key": "mcp-greeting"})
            check(is_err and "不存在" in text,
                  "data unchanged before write approval")

            # create_task -> pending.
            is_err, _, t = mcp.tool("create_task", {
                "project": "bitable",
                "job": {"name": "MCP 统计快照", "kind": "function",
                        "schedule": {"interval_secs": 3600},
                        "params": {"function": "statsSnapshot"}}})
            check(not is_err and t["status"] == "pending_approval",
                  "create_task pending approval")
            task_pending = t["pending_id"]
            is_err, _, tasks = mcp.tool("list_tasks", {"project": "bitable"})
            check(all(j["name"] != "MCP 统计快照" for j in tasks["jobs"]),
                  "task not created before approval")

            # Approve write + task via master API (settings path).
            r = master_api("POST",
                           f"/api/mcp/pending/{write_pending}/approve", {})
            check(r["status"] == "approved", "write approved via API")
            is_err, _, read = mcp.tool("read_data", {
                "project": "notes", "kind": "kv", "key": "mcp-greeting"})
            check(not is_err and read["value"] == {"from": "external-ai"},
                  "approved write read back via read_data")
            master_api("POST", f"/api/mcp/pending/{task_pending}/approve", {})
            is_err, _, tasks = mcp.tool("list_tasks", {"project": "bitable"})
            check(any(j["name"] == "MCP 统计快照" and j["source"] == "mcp"
                      for j in tasks["jobs"]),
                  "approved task listed with source=mcp")

            # Reject path: data stays unchanged.
            is_err, _, w2 = mcp.tool("write_data", {
                "project": "notes", "op": "kv_put",
                "key": "mcp-greeting", "value": "rejected-value"})
            master_api("POST",
                       f"/api/mcp/pending/{w2['pending_id']}/reject", {})
            is_err, _, read = mcp.tool("read_data", {
                "project": "notes", "kind": "kv", "key": "mcp-greeting"})
            check(read["value"] == {"from": "external-ai"},
                  "rejected write did not land")

            # Approve the CRM: installed, source=mcp, usable.
            r = master_api("POST",
                           f"/api/mcp/pending/{app_pending}/approve", {})
            check(r["status"] == "approved" and "已安装" in r["result"],
                  f"CRM approved: {r['result']}")
            registry = master_api("GET", "/api/apps")
            crm = next(a for a in registry["apps"] if a["id"] == "crm")
            check(crm["source"] == "mcp" and crm["built"]
                  and crm["approval_state"] == "approved",
                  f"CRM in registry: source={crm['source']} built={crm['built']}")

            # Open the app origin, take the injected token, record data.
            req = urllib.request.Request(
                ORIGIN + "/", headers={"Host": f"crm.localhost:{PORT}"})
            with urllib.request.urlopen(req, timeout=5) as resp:
                page = resp.read().decode()
                csp = resp.headers.get("content-security-policy", "")
            check("__JM_APP__" in page and "客户管理" in page,
                  "CRM page served with injected token")
            check("connect-src 'self'" in csp, "CRM served with restrictive CSP")
            token = re.search(r'token:"([^"]+)"', page).group(1)
            doc = {"id": "c-1", "name": "张三", "phone": "138", "note": "首单"}
            req = urllib.request.Request(
                ORIGIN + "/api/projects/crm/collections/customers",
                method="POST", data=json.dumps(doc).encode(),
                headers={"Authorization": f"Bearer {token}",
                         "Content-Type": "application/json",
                         "Host": f"crm.localhost:{PORT}"})
            with urllib.request.urlopen(req, timeout=5) as resp:
                check(resp.status == 201, "record customer via app token")
            is_err, _, read = mcp.tool("read_data", {
                "project": "crm", "kind": "collection",
                "collection": "customers"})
            check(read["documents"][0]["name"] == "张三",
                  "customer read back via MCP read_data")

            # Revise with an added permission: pending again, then
            # approval grants it (old version kept working meanwhile).
            is_err, _, rev = mcp.tool("submit_app", {
                "manifest": {**manifest,
                             "permissions": ["data.collections", "data.kv"]},
                "html": crm_html})
            check(not is_err and rev["revise"] and rev["version"] == "0.1.1",
                  "revise submit pending with bumped version")
            registry = master_api("GET", "/api/apps")
            crm = next(a for a in registry["apps"] if a["id"] == "crm")
            check(crm["approved_permissions"] == ["data.collections"],
                  "added permission not granted before re-approval")
            master_api("POST",
                       f"/api/mcp/pending/{rev['pending_id']}/approve", {})
            registry = master_api("GET", "/api/apps")
            crm = next(a for a in registry["apps"] if a["id"] == "crm")
            check(set(crm["approved_permissions"])
                  == {"data.collections", "data.kv"}
                  and crm["version"] == "0.1.1",
                  "revise approved: new permission granted, version bumped")

            # Audit log covers calls + decisions, bodies redacted.
            status = master_api("GET", "/api/mcp/status")
            tools = [a["tool"] for a in status["audit"]]
            check("submit_app" in tools and "write_data" in tools
                  and "pending_approve" in tools
                  and "pending_reject" in tools,
                  f"audit log tools: {sorted(set(tools))}")
            check(all("evil.example" not in a["args_summary"]
                      for a in status["audit"]),
                  "audit args summaries redact html bodies")
            check(status["pending"] == [], "pending queue drained")

            # Disable again: calls refused.
            master_api("POST", "/api/mcp/config", {"enabled": False})
            is_err, text, _ = mcp.tool("list_apps")
            check(is_err and "未开启" in text, "disabled again refuses calls")
        finally:
            mcp.close()
    finally:
        daemon.terminate()
        daemon.wait(timeout=5)
        shutil.rmtree(DATA_DIR, ignore_errors=True)
    print("ALL MCP CHECKS PASSED")


if __name__ == "__main__":
    sys.exit(main())
