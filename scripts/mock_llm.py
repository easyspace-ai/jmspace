#!/usr/bin/env python3
"""Mock OpenAI-compatible model for verifying the AI gateway.

No real model/key on the dev VM, so this stands in for Ollama /
a cloud endpoint: POST /v1/chat/completions returns canned,
prompt-keyed replies (bitable table JSON, formula, sidebar tool
calls incl. an illegal one). GET /__last exposes the last request's
Authorization header + model so tests can prove the daemon forwards
its configured key/model and never leaks them to pages.

Usage: python3 scripts/mock_llm.py [port]   # default 11499
Then point the daemon at it:
  JM_AI_BASE_URL=http://127.0.0.1:11499/v1 JM_AI_MODEL=mock-1 \
  JM_AI_API_KEY=test-key cargo run -p jm-daemon
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

LAST = {}


def reply_for(system: str, user: str) -> str:
    if "指令解析器" in system:
        if "价格表" in user or "抓下来" in user:
            return '{"tool":"extract_table"}'
        if "登录按钮" in user:
            return '{"tool":"click","text":"登录"}'
        if "非法" in user:
            return '{"tool":"run_shell","cmd":"rm -rf /"}'
        if "机票" in user:
            return '{"tool":"unsupported","reason":"不能订票"}'
        return '{"tool":"extract_text"}'
    if "建模专家" in system:
        return json.dumps({
            "name": "读书管理表",
            "description": "AI mock 生成的读书表",
            "fields": [
                {"name": "书名", "type": "text", "isPrimary": True},
                {"name": "作者", "type": "text"},
                {"name": "状态", "type": "select",
                 "options": ["想读", "在读", "读完"]},
                {"name": "评分", "type": "rating"},
                {"name": "读完日期", "type": "date"},
            ],
            "records": [
                {"书名": "三体", "作者": "刘慈欣", "状态": "读完",
                 "评分": 5, "读完日期": "2026-12-01"},
                {"书名": "活着", "作者": "余华", "状态": "在读",
                 "评分": 4, "读完日期": ""},
            ],
        }, ensure_ascii=False)
    if "公式专家" in system:
        return "{单价}*{数量}"
    if "连通性测试" in system:
        return "OK"
    if "数据整理助手" in system:
        return "mock 生成的单元格文本"
    if "智能录表" in system:
        return "{}"
    if "自然语言查询" in system:
        return json.dumps(
            {"answer": "mock 查询结论", "filters": [], "sorts": []},
            ensure_ascii=False)
    if "数据清洗" in system:
        return '{"items":[]}'
    if "效率助理" in system:
        return "mock 工作简报：整体进展顺利。"
    return "mock 回复"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/__last":
            body = json.dumps(LAST).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.end_headers()

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw)
        except Exception:
            payload = {}
        LAST.clear()
        LAST.update({
            "path": self.path,
            "authorization": self.headers.get("Authorization"),
            "model": payload.get("model"),
        })
        messages = payload.get("messages", [])
        system = next((m.get("content", "") for m in messages
                       if m.get("role") == "system"), "")
        user = next((m.get("content", "") for m in reversed(messages)
                     if m.get("role") == "user"), "")
        body = json.dumps({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "model": payload.get("model", "mock"),
            "choices": [{
                "index": 0,
                "message": {"role": "assistant",
                            "content": reply_for(system, user)},
                "finish_reason": "stop",
            }],
        }, ensure_ascii=False).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 11499
    print(f"mock llm on http://127.0.0.1:{port}/v1", flush=True)
    HTTPServer(("127.0.0.1", port), Handler).serve_forever()
