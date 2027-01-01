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
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LAST = {}

CRM_HTML_V1 = """<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>客户管理 CRM</title>
<style>
  *{box-sizing:border-box;margin:0;padding:0}
  body{font-family:-apple-system,"PingFang SC","Microsoft YaHei",sans-serif;background:#f0f4f9;color:#202124;padding:32px}
  h1{font-size:24px;margin-bottom:6px}.sub{color:#5f6368;font-size:13px;margin-bottom:20px}
  .card{background:#fff;border-radius:14px;padding:20px;box-shadow:0 1px 3px rgba(60,64,67,.15);margin-bottom:18px;max-width:860px}
  .row{display:flex;gap:10px;flex-wrap:wrap}
  input,select{height:38px;border:1px solid #dadce0;border-radius:9px;padding:0 12px;font-size:14px;outline:none}
  input:focus,select:focus{border-color:#1a73e8}
  button{height:38px;padding:0 18px;border:0;border-radius:9px;background:#1a73e8;color:#fff;font-size:14px;cursor:pointer}
  button.del{background:#fce8e6;color:#a50e0e;height:30px;padding:0 12px;font-size:12px}
  table{width:100%;border-collapse:collapse;font-size:14px}
  th,td{text-align:left;padding:10px 8px;border-bottom:1px solid #e8eaed}
  th{color:#5f6368;font-weight:600}
  .empty{color:#80868b;text-align:center;padding:28px}
  #banner{display:none;background:#fce8e6;color:#a50e0e;border-radius:9px;padding:10px 14px;margin-bottom:14px;font-size:13px}
</style></head><body>
<h1>🤝 客户管理 CRM</h1>
<p class="sub">AI 生成 · 数据存底座，重启不丢</p>
<div id="banner"></div>
<div class="card"><div class="row">
  <input id="cust-name" placeholder="客户姓名" style="flex:1">
  <input id="cust-phone" placeholder="电话" style="flex:1">
  <input id="cust-company" placeholder="公司" style="flex:1">
  <select id="cust-status"><option>潜在</option><option>跟进中</option><option>已成交</option></select>
  <button id="add-btn">添加客户</button>
</div></div>
<div class="card"><table>
  <thead><tr><th>姓名</th><th>电话</th><th>公司</th><th>状态</th><th></th></tr></thead>
  <tbody id="list"></tbody>
</table><div class="empty" id="empty">暂无客户，在上方添加第一位。</div></div>
<script>
  var app = window.__JM_APP__ || {};
  var API = '/api/projects/' + encodeURIComponent(app.project || 'crm') + '/collections/customers';
  function api(path, opts) {
    opts = opts || {};
    opts.headers = Object.assign({'content-type':'application/json'},
      app.token ? {authorization:'Bearer ' + app.token} : {});
    return fetch(API + path, opts).then(function(res){
      if (!res.ok) return res.text().then(function(t){ throw new Error('底座 ' + res.status + '：' + t); });
      return res.status === 204 ? null : res.json();
    });
  }
  function esc(s){return String(s==null?'':s).replace(/[&<>"']/g,function(c){
    return {'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c];});}
  function showError(e){var b=document.getElementById('banner');b.style.display='block';
    b.textContent='⚠ '+(e&&e.message?e.message:e);}
  var customers = [];
  function render(){
    var list=document.getElementById('list');
    document.getElementById('empty').style.display=customers.length?'none':'block';
    list.innerHTML=customers.map(function(c){
      return '<tr><td>'+esc(c.name)+'</td><td>'+esc(c.phone)+'</td><td>'+esc(c.company)+
        '</td><td>'+esc(c.status)+'</td><td><button class="del" data-del="'+esc(c.id)+'">删除</button></td></tr>';
    }).join('');
    Array.prototype.forEach.call(list.querySelectorAll('[data-del]'),function(btn){
      btn.onclick=function(){
        api('/'+encodeURIComponent(btn.getAttribute('data-del')),{method:'DELETE'})
          .then(load).catch(showError);
      };
    });
  }
  function load(){
    return api('').then(function(r){customers=r.documents||[];render();}).catch(showError);
  }
  document.getElementById('add-btn').onclick=function(){
    var name=document.getElementById('cust-name').value.trim();
    if(!name){showError(new Error('请填写客户姓名'));return;}
    var doc={id:'cust-'+Date.now(),name:name,
      phone:document.getElementById('cust-phone').value.trim(),
      company:document.getElementById('cust-company').value.trim(),
      status:document.getElementById('cust-status').value,
      created_at:Date.now()};
    api('',{method:'POST',body:JSON.stringify(doc)}).then(function(){
      document.getElementById('cust-name').value='';
      document.getElementById('cust-phone').value='';
      document.getElementById('cust-company').value='';
      load();
    }).catch(showError);
  };
  load();
</script></body></html>"""

# v2: adds search + note field; same collection/doc shape (note optional)
CRM_HTML_V2 = CRM_HTML_V1.replace(
    '<div class="card"><table>',
    '<div class="card"><div class="row"><input id="search" placeholder="搜索姓名/公司/电话" style="flex:1"></div></div>\n<div class="card"><table>',
).replace(
    '<th>状态</th><th></th>',
    '<th>状态</th><th>备注</th><th></th>',
).replace(
    "return '<tr><td>'+esc(c.name)+'</td><td>'+esc(c.phone)+'</td><td>'+esc(c.company)+\n        '</td><td>'+esc(c.status)+'</td>",
    "return '<tr><td>'+esc(c.name)+'</td><td>'+esc(c.phone)+'</td><td>'+esc(c.company)+\n        '</td><td>'+esc(c.status)+'</td><td>'+esc(c.note||'')+'</td>",
).replace(
    "  function render(){",
    "  function render(){\n    var q=(document.getElementById('search').value||'').trim().toLowerCase();\n    var shown=customers.filter(function(c){return !q||(c.name+' '+c.company+' '+c.phone).toLowerCase().indexOf(q)>=0;});",
).replace(
    "list.innerHTML=customers.map(function(c){",
    "list.innerHTML=shown.map(function(c){",
).replace(
    "  load();\n</script>",
    "  document.getElementById('search').addEventListener('input',render);\n  load();\n</script>",
)


def crm_app_json(html):
    return json.dumps({
        "id": "crm", "name": "客户管理 CRM",
        "description": "客户录入、列表与状态跟进，数据存底座",
        "icon": "🤝", "color": "#1a73e8",
        "permissions": ["data.collections"],
        "html": html,
    }, ensure_ascii=False)


def reply_for(system: str, user: str) -> str:
    if "APP 生成器" in system:
        # Revise requests carry the current source; return v2 with
        # search + note (same id/collection, old docs still render).
        if "原应用" in user or "修订" in system:
            return crm_app_json(CRM_HTML_V2)
        return crm_app_json(CRM_HTML_V1)
    if "指令规划器" in system or "指令解析器" in system:
        if "不存在的输入框" in user:
            # Two-step plan whose first step fails until the page
            # gains #late-input; verifies stop-and-retry.
            return ('{"steps":[{"tool":"fill","selector":"#late-input","value":"重试成功"},'
                    '{"tool":"extract_table"}]}')
        if "存入多维表格" in user or "存到多维表格" in user:
            return ('{"steps":[{"tool":"extract_table"},'
                    '{"tool":"save_to_bitable","from_previous":true}]}')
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
        reply = reply_for(system, user)
        if "流式错误" in user:
            reply = "这是一段足够长的流式回复用来在中途注入错误事件继续输出更多内容"
        usage = {
            "prompt_tokens": max(1, (len(system) + len(user)) // 4),
            "completion_tokens": max(1, len(reply) // 4),
            "total_tokens": max(1, (len(system) + len(user)) // 4) + max(1, len(reply) // 4),
        }
        if payload.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            LAST["stream"] = True
            LAST["stream_cancelled"] = False
            slow = "慢速流" in user
            chunks = [reply[i:i + 6] for i in range(0, len(reply), 6)] or [reply]
            if slow:
                chunks = [f"chunk-{i} " for i in range(40)]
            try:
                for i, chunk in enumerate(chunks):
                    if "流式错误" in user and i == 2:
                        err = {"error": {"message": "mock 中途流式错误"}}
                        self.wfile.write(f"data: {json.dumps(err, ensure_ascii=False)}\n\n".encode())
                        self.wfile.flush()
                        return
                    frame = {"id": "chatcmpl-mock", "object": "chat.completion.chunk",
                             "model": payload.get("model", "mock"),
                             "choices": [{"index": 0, "delta": {"content": chunk},
                                          "finish_reason": None}]}
                    self.wfile.write(f"data: {json.dumps(frame, ensure_ascii=False)}\n\n".encode())
                    self.wfile.flush()
                    time.sleep(0.25 if slow else 0.02)
                if (payload.get("stream_options") or {}).get("include_usage"):
                    frame = {"id": "chatcmpl-mock", "object": "chat.completion.chunk",
                             "model": payload.get("model", "mock"), "choices": [],
                             "usage": usage}
                    self.wfile.write(f"data: {json.dumps(frame, ensure_ascii=False)}\n\n".encode())
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                LAST["stream_cancelled"] = True
            return
        LAST["stream"] = False
        body = json.dumps({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "model": payload.get("model", "mock"),
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": reply},
                "finish_reason": "stop",
            }],
            "usage": usage,
        }, ensure_ascii=False).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 11499
    print(f"mock llm on http://127.0.0.1:{port}/v1", flush=True)
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
