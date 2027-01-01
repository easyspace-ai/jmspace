//! jm-mcp: stdio MCP server for jmspace.
//!
//! External AI clients (Claude Code, Cursor, …) spawn this binary
//! and speak MCP over stdin/stdout (newline-delimited JSON-RPC).
//! It is a thin translator: it reads the master token from the
//! local data dir (the external AI never sees it) and forwards
//! every tool call to the daemon's master-only `POST /api/mcp/call`,
//! where the on/off switch, static validation, the
//! pending-approval queue and the audit log live. Reads run
//! directly; writes (submit_app / write_data / create_task) only
//! enqueue a pending item the user approves in the shell settings
//! page. There is no playground_eval: MCP never runs arbitrary JS
//! in the daemon.
//!
//! Config: `--data-dir <path>` / JM_DATA_DIR (master-token
//! location, default per-user data dir), `--daemon-url <origin>` /
//! JM_DAEMON_URL (default http://127.0.0.1:8787). The daemon must
//! be running (open jmspace, or run jm-daemon standalone) and MCP
//! access enabled in jmspace settings; both failures are reported
//! as tool errors with instructions, never as silent no-ops.

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

struct Config {
    data_dir: PathBuf,
    daemon_url: String,
}

fn config() -> Config {
    let mut cfg = Config {
        data_dir: jm_contracts::default_data_dir(),
        daemon_url: std::env::var("JM_DAEMON_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8787".into())
            .trim_end_matches('/')
            .to_string(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                cfg.data_dir = PathBuf::from(args.next().expect("--data-dir needs a value"))
            }
            "--daemon-url" => {
                cfg.daemon_url = args
                    .next()
                    .expect("--daemon-url needs a value")
                    .trim_end_matches('/')
                    .to_string()
            }
            "--help" | "-h" => {
                println!(
                    "jm-mcp [--data-dir path] [--daemon-url origin]\n\
                     stdio MCP server for jmspace; see README \"MCP\" section."
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("jm-mcp: unknown argument {other} (try --help)");
                std::process::exit(2);
            }
        }
    }
    cfg
}

fn master_token(cfg: &Config) -> Result<String, String> {
    if let Ok(t) = std::env::var("JM_MASTER_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Ok(t);
        }
    }
    let path = cfg.data_dir.join("master-token");
    let raw = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "读不到 jmspace 主令牌（{}）：请先打开一次 jmspace（或启动 jm-daemon）生成数据目录，\
             或用 --data-dir/JM_DATA_DIR 指向正确的数据目录",
            path.display()
        )
    })?;
    let token = raw.trim().to_string();
    if token.is_empty() {
        Err(format!("主令牌文件为空：{}", path.display()))
    } else {
        Ok(token)
    }
}

/// Minimal HTTP/1.1 POST with bearer token; returns (status, body).
fn http_post_json(
    origin: &str,
    path: &str,
    token: &str,
    json_body: &str,
) -> Result<(u16, String), String> {
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .ok_or_else(|| format!("daemon 地址不合法：{origin}"))?
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(authority).map_err(|e| {
        format!(
            "连不上 jm-daemon（{origin}）：{e}。请先打开 jmspace（外壳会自动拉起 daemon），\
             或单独启动 jm-daemon 后重试"
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAuthorization: Bearer {token}\r\n\
         Content-Length: {}\r\n\r\n{json_body}",
        json_body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or("daemon 返回了无法解析的响应")?;
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("daemon 返回了无法解析的响应")?;
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_string()
    };
    Ok((status, body))
}

fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some((size_line, tail)) = rest.split_once("\r\n") else {
            break;
        };
        let Ok(size) = usize::from_str_radix(size_line.trim(), 16) else {
            break;
        };
        if size == 0 || tail.len() < size {
            break;
        }
        out.push_str(&tail[..size]);
        rest = tail[size..].strip_prefix("\r\n").unwrap_or(&tail[size..]);
    }
    out
}

/// Forward one tool call to the daemon; Ok(result JSON) or
/// Err(message for the external AI).
fn call_tool(cfg: &Config, tool: &str, arguments: &Value) -> Result<Value, String> {
    let token = master_token(cfg)?;
    let body = json!({ "tool": tool, "arguments": arguments }).to_string();
    let (status, resp) = http_post_json(&cfg.daemon_url, "/api/mcp/call", &token, &body)?;
    let parsed: Value = serde_json::from_str(&resp)
        .map_err(|_| format!("daemon 返回了无法解析的响应（HTTP {status}）"))?;
    if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
    } else if let Some(e) = parsed.get("error").and_then(|v| v.as_str()) {
        Err(e.to_string())
    } else {
        Err(format!("daemon 拒绝了调用（HTTP {status}）：{resp}"))
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_apps",
            "description": "列出 jmspace 已安装 APP：id/名称/版本/来源（builtin/user/ai/mcp）/声明与已批准权限/入口 URL。只读，直接执行。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "app_status",
            "description": "查询某 APP 的安装与批准状态，包括尚未决定的 MCP 提交（pending_submissions）。只读。",
            "inputSchema": {
                "type": "object",
                "properties": { "app_id": { "type": "string", "description": "APP id，如 crm" } },
                "required": ["app_id"], "additionalProperties": false
            }
        },
        {
            "name": "submit_app",
            "description": "提交一个你写好的单文件静态 APP（manifest + html）到 jmspace。不会直接启用：先过静态安全检查，再进入待批准队列，用户在 jmspace 设置→MCP 区批准后才安装并出现在启动器。同 id 已装 APP 视为改版（旧版备份可回滚，新增权限随本次批准生效）。权限只能声明 data.kv/data.collections/files/ai.chat；html 禁止外链/eval/localStorage，数据走 window.__JM_APP__ 注入令牌的同源 collections/KV API。规范见仓库 skills/jmspace/SKILL.md。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": {
                        "type": "object",
                        "description": "APP manifest：id（小写字母开头）、name、description、icon（emoji）、color（#rrggbb）、permissions（最小集）",
                        "properties": {
                            "id": { "type": "string" },
                            "name": { "type": "string" },
                            "description": { "type": "string" },
                            "icon": { "type": "string" },
                            "color": { "type": "string" },
                            "permissions": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["id", "name"]
                    },
                    "html": { "type": "string", "description": "完整单文件 HTML（内联 style/script，无任何外部资源）" }
                },
                "required": ["manifest", "html"], "additionalProperties": false
            }
        },
        {
            "name": "read_data",
            "description": "读某 project（已装 APP id 或 playground 沙盒）的数据。kind=kv：不带 key 列出所有 key，带 key 读值。kind=collection：不带 id 列文档（limit 默认 100），带 id 读单个文档。只读，直接执行。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "kind": { "type": "string", "enum": ["kv", "collection"] },
                    "key": { "type": "string" },
                    "collection": { "type": "string" },
                    "id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                    "fork_id": { "type": "string", "description": "读分叉视图（单 key/单文档）" }
                },
                "required": ["project"], "additionalProperties": false
            }
        },
        {
            "name": "write_data",
            "description": "写某 project 的数据（kv_put/kv_delete/doc_put/doc_delete）到数据分叉：主数据不变，用户在设置→MCP 区或 Console「分叉审查」看 diff 批准后才合并生效，合并后可逐文档 undo。返回 fork_id；后续 write_data 带 fork_id 追加到同一分叉一起审查。read_data 带 fork_id 读分叉视图。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "op": { "type": "string", "enum": ["kv_put", "kv_delete", "doc_put", "doc_delete"] },
                    "key": { "type": "string" },
                    "value": { "description": "kv_put 的值（任意 JSON）" },
                    "collection": { "type": "string" },
                    "id": { "type": "string", "description": "文档 id（或用 document.id）" },
                    "document": { "type": "object", "description": "doc_put 的文档（JSON 对象）" },
                    "fork_id": { "type": "string", "description": "追加到已有分叉（上次 write_data 返回）" }
                },
                "required": ["project", "op"], "additionalProperties": false
            }
        },
        {
            "name": "list_tasks",
            "description": "列出定时任务（可按 project 过滤）。只读。",
            "inputSchema": {
                "type": "object",
                "properties": { "project": { "type": "string" } },
                "additionalProperties": false
            }
        },
        {
            "name": "create_task",
            "description": "提议为某 project 创建定时任务（kind=function 调 APP 的 base.schedule 处理函数；kind=crawl 抓 URL 表格/文本入库）。进入待批准队列，用户批准后才创建；运行时 daemon 复检 APP 的 tasks 权限。schedule 二选一：cron（5 段，UTC）或 interval_secs。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "kind": { "type": "string", "enum": ["function", "crawl"] },
                            "schedule": {
                                "type": "object",
                                "properties": {
                                    "cron": { "type": "string" },
                                    "interval_secs": { "type": "integer", "minimum": 1 }
                                }
                            },
                            "params": { "type": "object" },
                            "enabled": { "type": "boolean" }
                        },
                        "required": ["name", "kind", "schedule"]
                    }
                },
                "required": ["project", "job"], "additionalProperties": false
            }
        }
    ])
}

fn handle(cfg: &Config, msg: &Value) -> Option<Value> {
    let method = msg
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let id = msg.get("id").cloned();
    // Notifications (no id) need no response.
    let id = id?;
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    let result: Result<Value, (i64, String)> = match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            Ok(json!({
                "protocolVersion": requested,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "jmspace",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": "jmspace 本地应用底座：list_apps 看已装 APP；submit_app 提交你写好的单文件 APP（待用户在设置→MCP 区批准后安装）；read_data 只读数据；write_data/create_task 提议变更（同样待批准）。写 APP 前先读仓库 skills/jmspace/SKILL.md 的规范。",
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(cfg, name, &arguments) {
                Ok(result) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&result).unwrap_or_default(),
                    }],
                    "structuredContent": result,
                    "isError": false,
                })),
                Err(e) => Ok(json!({
                    "content": [{ "type": "text", "text": e }],
                    "isError": true,
                })),
            }
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": code, "message": message },
        }),
    })
}

fn main() {
    let cfg = config();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("jm-mcp: ignoring non-JSON line: {e}");
                continue;
            }
        };
        if let Some(resp) = handle(&cfg, &msg) {
            let _ = writeln!(stdout, "{resp}");
            let _ = stdout.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_and_tools_list() {
        let cfg = Config {
            data_dir: PathBuf::from("/tmp"),
            daemon_url: "http://127.0.0.1:8787".into(),
        };
        let resp = handle(
            &cfg,
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                    "params":{"protocolVersion":"2024-11-05"}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["serverInfo"]["name"], "jmspace");
        let resp = handle(&cfg, &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            [
                "list_apps",
                "app_status",
                "submit_app",
                "read_data",
                "write_data",
                "list_tasks",
                "create_task"
            ]
        );
        // Notification: no response. Unknown method: JSON-RPC error.
        assert!(
            handle(
                &cfg,
                &json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .is_none()
        );
        let resp = handle(&cfg, &json!({"jsonrpc":"2.0","id":3,"method":"nope"})).unwrap();
        assert_eq!(resp["error"]["code"], -32601);
    }
}
