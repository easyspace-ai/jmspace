//! Agent tools: operate the active content tab from the sidebar.
//!
//! Channel choice: in-process CDP via CEF's
//! `BrowserHost::execute_dev_tools_method` + a
//! `DevToolsMessageObserver`, rather than the remote-debugging
//! HTTP/WS port or executeJavaScript+console callbacks.
//! - Same CDP surface the headless layer and future MCP/LLM tools
//!   will use (`Runtime.evaluate`, `Page.captureScreenshot`).
//! - Results come back correlated by message id through the
//!   observer; no nonce plumbing through page-visible console.
//! - No listening port: nothing for web pages or other local
//!   processes to connect to. Only the trusted base:// sidebar can
//!   issue tool calls (bridge auth in the display handler), and
//!   page JS has no path to this API.
//!
//! Save-to-bitable runs here in Rust: the sidebar sends the payload
//! over the bridge, the shell attaches the daemon master token
//! (read from the local data dir, never exposed to any page) and
//! POSTs a bitable base document to the collections API.
//!
//! Free-text instructions: known phrasings parse deterministically
//! (no model call, incl. multi-step chains like 「提取表格并存入
//! 多维表格」); anything else goes to the daemon AI gateway
//! (master token, shell-side only) which must return a plan
//! `{"steps":[...]}` of AgentToolCalls, strictly validated whole
//! before anything executes. A plan containing write steps
//! (click/fill/save) asks for ONE confirmation listing every
//! step, then executes in order with per-step progress events,
//! stopping at the first failure for retry from that step. A
//! save step with `from_previous` consumes the extract context
//! kept host-side and lands in a data fork for review (slice 11),
//! never directly in main data.

use cef::*;
use jm_contracts::{AgentToolCall, AgentToolResult};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::daemon;

#[derive(Clone, Copy, PartialEq)]
enum PendingKind {
    Evaluate,
    Screenshot,
}

struct Pending {
    tool: String,
    kind: PendingKind,
    tab_title: String,
    tab_url: String,
    /// Set when this call is one step of a multi-step plan; the
    /// observer then advances the chain instead of pushing a
    /// standalone result.
    chain_plan_id: Option<u64>,
}

/// Data captured by an extract step, consumed by a following
/// `save_to_bitable { from_previous: true }` step. Kept host-side
/// so page data never round-trips through the model or the page.
#[derive(Clone, Default)]
struct ExtractCtx {
    title: String,
    url: String,
    rows: Vec<Vec<String>>,
    text: String,
}

struct Chain {
    id: u64,
    steps: Vec<AgentToolCall>,
    index: usize,
    extract: Option<ExtractCtx>,
}

fn chain() -> &'static Mutex<Option<Chain>> {
    static CHAIN: OnceLock<Mutex<Option<Chain>>> = OnceLock::new();
    CHAIN.get_or_init(|| Mutex::new(None))
}

/// Extract context retained after a chain ends/fails so a retry
/// (`resume_from` > 0) can still save what step 1 extracted.
fn retained_extract() -> &'static Mutex<Option<ExtractCtx>> {
    static RETAINED: OnceLock<Mutex<Option<ExtractCtx>>> = OnceLock::new();
    RETAINED.get_or_init(|| Mutex::new(None))
}

fn next_plan_id() -> u64 {
    static NEXT: AtomicI32 = AtomicI32::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed) as u64
}

/// Push a plan progress event; the sidebar renders/updates one
/// plan card per `plan_id` (phases: step_start / step_done /
/// step_failed / done).
fn push_plan_event(
    plan_id: u64,
    phase: &str,
    index: usize,
    total: usize,
    description: &str,
    extra: serde_json::Value,
) {
    let mut data = serde_json::json!({
        "plan_id": plan_id, "phase": phase, "index": index,
        "total": total, "description": description,
    });
    if let (Some(obj), Some(extra)) = (data.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    push_result(&AgentToolResult {
        tool: "plan".to_string(),
        ok: phase != "step_failed",
        data,
        error: String::new(),
        tab_title: String::new(),
        tab_url: String::new(),
    });
}

/// Assistant narration streamed from the daemon AI gateway
/// (`/api/ai/chat/stream`): each model delta is posted to the UI
/// thread as it arrives and appended in the sidebar. The done
/// frame carries a human summary that replaces the raw streamed
/// plan JSON. Wire shape: {stream_id, delta, done, source,
/// summary?}.
fn post_stream_chunk(stream_id: u64, delta: String, done: bool, summary: Option<String>) {
    let mut task = StreamTask::new(std::sync::Arc::new(Mutex::new(Some((
        stream_id, delta, done, summary,
    )))));
    post_task(ThreadId::UI, Some(&mut task));
}

wrap_task! {
    struct StreamTask {
        chunk: std::sync::Arc<Mutex<Option<(u64, String, bool, Option<String>)>>>,
    }

    impl Task {
        fn execute(&self) {
            if let Some((stream_id, delta, done, summary)) =
                self.chunk.lock().expect("stream mutex").take()
            {
                push_result(&AgentToolResult {
                    tool: "stream".to_string(),
                    ok: true,
                    data: serde_json::json!({
                        "stream_id": stream_id, "delta": delta,
                        "done": done, "source": "model",
                        "summary": summary,
                    }),
                    error: String::new(),
                    tab_title: String::new(),
                    tab_url: String::new(),
                });
            }
        }
    }
}

fn pending() -> &'static Mutex<HashMap<i32, Pending>> {
    static PENDING: OnceLock<Mutex<HashMap<i32, Pending>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn registrations() -> &'static Mutex<HashMap<u64, Registration>> {
    static REGS: OnceLock<Mutex<HashMap<u64, Registration>>> = OnceLock::new();
    REGS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_message_id() -> i32 {
    static NEXT: AtomicI32 = AtomicI32::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Push a tool result into the sidebar page.
pub fn push_result(result: &AgentToolResult) {
    let Ok(json) = serde_json::to_string(result) else {
        return;
    };
    if let Some(frame) = crate::sidebar_browser().and_then(|b| b.main_frame()) {
        let script = format!("window.__baseAgentOnResult && window.__baseAgentOnResult({json});");
        frame.execute_java_script(
            Some(&CefString::from(script.as_str())),
            Some(&CefString::from("base://sidebar")),
            0,
        );
    }
}

fn fail(tool: &str, tab_title: &str, tab_url: &str, error: String) {
    push_result(&AgentToolResult {
        tool: tool.to_string(),
        ok: false,
        data: serde_json::Value::Null,
        error,
        tab_title: tab_title.to_string(),
        tab_url: tab_url.to_string(),
    });
}

/// Free-text instruction entry point (UI thread). Deterministic
/// phrasings never touch the model; unknown ones go to the AI
/// gateway on a worker thread and come back via a UI task.
pub fn run_instruction(text: &str) {
    if let Some(steps) = jm_contracts::parse_agent_plan_instruction(text) {
        confirm_or_run_plan(steps);
        return;
    }
    if let Some(call) = jm_contracts::parse_agent_instruction(text) {
        confirm_or_run(call);
        return;
    }
    // AI app creation / revision intents are deterministic too:
    // they must never be guessed by the tool-call LLM.
    if let Some(revise_id) = revise_intent(text) {
        create_app(text, Some(revise_id));
        return;
    }
    if is_create_app_intent(text) {
        create_app(text, None);
        return;
    }
    let (tab_title, tab_url) = crate::active_tab_snapshot()
        .map(|(_, title, url, _)| (title, url))
        .unwrap_or_default();
    let text = text.to_string();
    std::thread::spawn(move || {
        let result = llm_plan(&text, &tab_title, &tab_url);
        post_resolved(result);
    });
}

/// Write tools from an instruction need explicit sidebar
/// confirmation; read tools run immediately.
fn confirm_or_run(call: AgentToolCall) {
    confirm_or_run_plan(vec![call]);
}

/// One confirmation covers the whole chain: every step is listed
/// (write steps marked; a save step notes it lands in a data
/// fork for review, main data untouched until merged). Read-only
/// plans run immediately.
fn confirm_or_run_plan(steps: Vec<AgentToolCall>) {
    if steps.iter().any(|c| c.is_write()) {
        push_result(&AgentToolResult {
            tool: "plan_confirm".to_string(),
            ok: true,
            data: serde_json::json!({
                "steps": steps.iter().map(|c| serde_json::json!({
                    "description": c.describe(),
                    "write": c.is_write(),
                    "call": serde_json::to_value(c).unwrap_or(serde_json::Value::Null),
                })).collect::<Vec<_>>(),
            }),
            error: String::new(),
            tab_title: String::new(),
            tab_url: String::new(),
        });
    } else {
        run_plan(steps, 0);
    }
}

/// Bridge entry: sidebar confirmed a plan, or retries a failed
/// one from `resume_from`. Steps are re-validated as a plan
/// before anything runs.
pub fn run_plan(steps: Vec<AgentToolCall>, resume_from: usize) {
    let value = serde_json::json!({
        "steps": steps.iter()
            .map(|c| serde_json::to_value(c).unwrap_or(serde_json::Value::Null))
            .collect::<Vec<_>>(),
    });
    let steps = match jm_contracts::validate_agent_plan(&value) {
        Ok(steps) => steps,
        Err(e) => {
            fail("plan", "", "", format!("计划不合法，未执行：{e}"));
            return;
        }
    };
    if resume_from >= steps.len() {
        fail("plan", "", "", "重试位置超出计划步数".into());
        return;
    }
    let extract = if resume_from > 0 {
        retained_extract().lock().expect("retained").clone()
    } else {
        None
    };
    let id = next_plan_id();
    *chain().lock().expect("chain") = Some(Chain {
        id,
        steps,
        index: resume_from,
        extract,
    });
    execute_step();
}

fn execute_step() {
    let (id, index, total, call, extract) = {
        let guard = chain().lock().expect("chain");
        let Some(c) = guard.as_ref() else { return };
        (
            c.id,
            c.index,
            c.steps.len(),
            c.steps[c.index].clone(),
            c.extract.clone(),
        )
    };
    push_plan_event(
        id,
        "step_start",
        index,
        total,
        &call.describe(),
        serde_json::Value::Null,
    );
    // Resolve save-from-previous against the chain extract ctx.
    let call = match call {
        AgentToolCall::SaveToBitable {
            title,
            source_url,
            rows,
            text,
            from_previous: true,
        } => {
            let Some(ctx) = extract else {
                fail_step(id, index, total, "上一步没有可保存的提取结果".into());
                return;
            };
            AgentToolCall::SaveToBitable {
                title: if title.is_empty() {
                    format!(
                        "{}（Agent 提取）",
                        if ctx.title.is_empty() {
                            "Agent 提取"
                        } else {
                            &ctx.title
                        }
                    )
                } else {
                    title
                },
                source_url: if source_url.is_empty() {
                    ctx.url.clone()
                } else {
                    source_url
                },
                rows: if rows.is_empty() {
                    ctx.rows.clone()
                } else {
                    rows
                },
                text: if text.is_empty() {
                    ctx.text.clone()
                } else {
                    text
                },
                from_previous: false,
            }
        }
        other => other,
    };
    run_inner(call, Some(id));
}

fn extract_ctx_from(result: &AgentToolResult) -> Option<ExtractCtx> {
    let d = &result.data;
    let title = d
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or(&result.tab_title)
        .to_string();
    let url = d
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or(&result.tab_url)
        .to_string();
    match result.tool.as_str() {
        "extract_text" => Some(ExtractCtx {
            title,
            url,
            rows: Vec::new(),
            text: d
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        }),
        "extract_links" => {
            let links = d
                .get("links")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut rows = vec![vec!["文本".to_string(), "链接".to_string()]];
            for l in links {
                rows.push(vec![
                    l.get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    l.get("href")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                ]);
            }
            Some(ExtractCtx {
                title,
                url,
                rows,
                text: String::new(),
            })
        }
        "extract_table" => {
            let rows = d
                .get("tables")
                .and_then(|v| v.as_array())
                .and_then(|t| t.first())
                .and_then(|t| t.get("rows"))
                .and_then(|v| v.as_array())
                .map(|rows| {
                    rows.iter()
                        .map(|r| {
                            r.as_array()
                                .map(|cells| {
                                    cells
                                        .iter()
                                        .map(|c| c.as_str().unwrap_or_default().to_string())
                                        .collect()
                                })
                                .unwrap_or_default()
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ExtractCtx {
                title,
                url,
                rows,
                text: String::new(),
            })
        }
        _ => None,
    }
}

fn complete_step(result: AgentToolResult) {
    let (id, index, total) = {
        let mut guard = chain().lock().expect("chain");
        let Some(c) = guard.as_mut() else { return };
        if let Some(ctx) = extract_ctx_from(&result) {
            *retained_extract().lock().expect("retained") = Some(ctx.clone());
            c.extract = Some(ctx);
        }
        let done = (c.id, c.index, c.steps.len());
        c.index += 1;
        done
    };
    push_plan_event(
        id,
        "step_done",
        index,
        total,
        "",
        serde_json::json!({"result": serde_json::to_value(&result).unwrap_or_default()}),
    );
    let finished = {
        let guard = chain().lock().expect("chain");
        guard
            .as_ref()
            .map(|c| c.index >= c.steps.len())
            .unwrap_or(true)
    };
    if finished {
        *chain().lock().expect("chain") = None;
        push_plan_event(id, "done", total, total, "", serde_json::Value::Null);
    } else {
        execute_step();
    }
}

fn fail_step(id: u64, index: usize, total: usize, error: String) {
    // Stop the chain here; the sidebar offers retry from this
    // step (extract ctx retained host-side for a save retry).
    *chain().lock().expect("chain") = None;
    push_plan_event(
        id,
        "step_failed",
        index,
        total,
        "",
        serde_json::json!({"error": error}),
    );
}

/// Route a finished tool result: chain steps advance the plan,
/// standalone calls push straight to the sidebar.
fn route_result(chain_plan_id: Option<u64>, result: AgentToolResult) {
    match chain_plan_id {
        Some(_) if result.ok => complete_step(result),
        Some(id) => {
            let (index, total) = {
                let guard = chain().lock().expect("chain");
                guard
                    .as_ref()
                    .map(|c| (c.index, c.steps.len()))
                    .unwrap_or((0, 0))
            };
            let _ = id;
            fail_step(id, index, total, result.error.clone());
        }
        None => {
            if let Some(ctx) = extract_ctx_from(&result) {
                *retained_extract().lock().expect("retained") = Some(ctx);
            }
            push_result(&result);
        }
    }
}

wrap_task! {
    struct ResolvedTask {
        result: std::sync::Arc<Mutex<Option<Result<Vec<AgentToolCall>, String>>>>,
    }

    impl Task {
        fn execute(&self) {
            if let Some(result) = self.result.lock().expect("resolved mutex").take() {
                match result {
                    Ok(steps) => confirm_or_run_plan(steps),
                    Err(error) => push_result(&AgentToolResult {
                        tool: "instruction".to_string(),
                        ok: false,
                        data: serde_json::Value::Null,
                        error,
                        tab_title: String::new(),
                        tab_url: String::new(),
                    }),
                }
            }
        }
    }
}

fn post_resolved(result: Result<Vec<AgentToolCall>, String>) {
    let mut task = ResolvedTask::new(std::sync::Arc::new(Mutex::new(Some(result))));
    post_task(ThreadId::UI, Some(&mut task));
}

const LLM_SYSTEM_PROMPT: &str = "你是浏览器 Agent 的指令规划器。把用户指令转换成一个多步计划 JSON：{\"steps\":[工具调用,...]}，只输出 JSON，不要解释、不要代码块。单步指令也用 steps 数组（长度 1）。最多 8 步。\n\
可用工具：\n\
- {\"tool\":\"extract_text\"} 提取当前页文本\n\
- {\"tool\":\"extract_links\"} 提取当前页链接\n\
- {\"tool\":\"extract_table\"} 提取当前页表格\n\
- {\"tool\":\"screenshot\"} 截取当前页\n\
- {\"tool\":\"click\",\"text\":\"元素可见文本\"} 或 {\"tool\":\"click\",\"selector\":\"CSS选择器\"}\n\
- {\"tool\":\"fill\",\"selector\":\"CSS选择器\",\"value\":\"要填写的值\"}\n\
- {\"tool\":\"save_to_bitable\",\"from_previous\":true} 把上一步提取的数据存入多维表格（写入分叉待审查）；保存页面内容时先 extract_table/extract_text 再用这一步，不要把页面数据抄进 rows\n\
- {\"tool\":\"save_to_bitable\",\"title\":\"标题\",\"rows\":[[\"列1\",\"列2\"]]} 仅当指令本身包含要保存的数据时使用\n\
如果指令无法用这些工具完成，输出 {\"tool\":\"unsupported\",\"reason\":\"简短原因\"}。";

/// Ask the daemon AI gateway (streaming) to turn an instruction
/// into a tool plan. Model deltas are pushed to the sidebar as
/// they arrive; the finished plan is strictly validated and
/// anything malformed is an error and nothing executes.
fn llm_plan(text: &str, tab_title: &str, tab_url: &str) -> Result<Vec<AgentToolCall>, String> {
    let Some(token) = daemon::master_token() else {
        return Err(
            "无法取得 daemon 主令牌（远程 daemon 需设置 JM_MASTER_TOKEN），AI 理解不可用。\
             可直接使用指令："
                .to_string()
                + &jm_contracts::AGENT_SUPPORTED_INSTRUCTIONS.join("、"),
        );
    };
    let user = format!("当前标签页：{tab_title}（{tab_url}）\n用户指令：{text}");
    let body = serde_json::json!({
        "messages": [
            {"role": "system", "content": LLM_SYSTEM_PROMPT},
            {"role": "user", "content": user},
        ],
        "temperature": 0.0,
        "max_tokens": 512,
    });
    let stream_id = next_plan_id();
    let mut content = String::new();
    let mut stream_error: Option<String> = None;
    let origin = daemon::origin();
    let result = daemon::stream_sse_post(
        &origin,
        "/api/ai/chat/stream",
        &token,
        &body.to_string(),
        &mut |event, data| {
            let v: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
            match event {
                "delta" => {
                    if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                        content.push_str(d);
                        post_stream_chunk(stream_id, d.to_string(), false, None);
                    }
                }
                "done" => {
                    if let Some(c) = v.get("content").and_then(|c| c.as_str()) {
                        content = c.to_string();
                    }
                }
                "error" => {
                    stream_error = Some(
                        v.get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("AI 流式响应错误")
                            .to_string(),
                    );
                }
                _ => {}
            }
        },
    );
    let outcome = match (result, stream_error) {
        (Err(e), _) => Err(e),
        (Ok(()), Some(e)) => Err(e),
        (Ok(()), None) => parse_llm_plan(content.trim()),
    };
    // Close the stream bubble: summary replaces raw plan JSON on
    // success; empty summary removes the bubble on failure (the
    // error itself is pushed by the resolved task).
    let summary = match &outcome {
        Ok(steps) => format!(
            "AI 规划了 {} 步：{}",
            steps.len(),
            steps
                .iter()
                .map(|c| c.describe())
                .collect::<Vec<_>>()
                .join(" → ")
        ),
        Err(_) => String::new(),
    };
    post_stream_chunk(stream_id, String::new(), true, Some(summary));
    outcome
}

/// Extract + strictly validate the plan JSON from model text.
/// A bare single tool-call object is accepted as a 1-step plan.
fn parse_llm_plan(content: &str) -> Result<Vec<AgentToolCall>, String> {
    let trimmed = content.trim();
    let candidate = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    let value: serde_json::Value = serde_json::from_str(candidate)
        .or_else(|_| {
            let start = candidate.find('{');
            let end = candidate.rfind('}');
            match (start, end) {
                (Some(s), Some(e)) if e > s => serde_json::from_str(&candidate[s..=e]),
                _ => Err(serde_json::Error::io(std::io::Error::other("no json"))),
            }
        })
        .map_err(|_| {
            format!(
                "AI 返回的内容不是合法的计划 JSON，未执行。原文：{}",
                content.chars().take(200).collect::<String>()
            )
        })?;
    if value.get("tool").and_then(|t| t.as_str()) == Some("unsupported") {
        let reason = value
            .get("reason")
            .and_then(|r| r.as_str())
            .unwrap_or("超出当前工具能力");
        return Err(format!(
            "AI 判断该指令无法用现有工具完成：{reason}。可直接使用指令：{}",
            jm_contracts::AGENT_SUPPORTED_INSTRUCTIONS.join("、")
        ));
    }
    jm_contracts::validate_agent_plan(&value)
        .map_err(|e| format!("AI 产出的计划不合法，未执行：{e}"))
}

/// Entry point from the bridge. Runs on the UI thread.
pub fn run(call: AgentToolCall) {
    run_inner(call, None);
}

fn run_inner(call: AgentToolCall, chain_plan_id: Option<u64>) {
    let tool = call.name().to_string();
    if let AgentToolCall::SaveToBitable {
        title,
        source_url,
        rows,
        text,
        from_previous,
    } = call
    {
        // Standalone from_previous (sidebar save button after a
        // chain extract) resolves against the retained ctx.
        let (title, source_url, rows, text) = if from_previous {
            match retained_extract().lock().expect("retained").clone() {
                Some(ctx) => (
                    if title.is_empty() {
                        format!("{}（Agent 提取）", ctx.title)
                    } else {
                        title
                    },
                    if source_url.is_empty() {
                        ctx.url
                    } else {
                        source_url
                    },
                    if rows.is_empty() { ctx.rows } else { rows },
                    if text.is_empty() { ctx.text } else { text },
                ),
                None => {
                    route_result(
                        chain_plan_id,
                        AgentToolResult {
                            tool,
                            ok: false,
                            data: serde_json::Value::Null,
                            error: "没有可保存的提取结果，请先提取".into(),
                            tab_title: title,
                            tab_url: source_url,
                        },
                    );
                    return;
                }
            }
        } else {
            (title, source_url, rows, text)
        };
        let result = match save_to_bitable(&title, &source_url, &rows, &text) {
            Ok(data) => AgentToolResult {
                tool,
                ok: true,
                data,
                error: String::new(),
                tab_title: title,
                tab_url: source_url,
            },
            Err(error) => AgentToolResult {
                tool,
                ok: false,
                data: serde_json::Value::Null,
                error,
                tab_title: title,
                tab_url: source_url,
            },
        };
        route_result(chain_plan_id, result);
        return;
    }

    let fail_here = |tool: &str, title: &str, url: &str, error: String| {
        route_result(
            chain_plan_id,
            AgentToolResult {
                tool: tool.to_string(),
                ok: false,
                data: serde_json::Value::Null,
                error,
                tab_title: title.to_string(),
                tab_url: url.to_string(),
            },
        );
    };
    let Some((tab_id, tab_title, tab_url, browser)) = crate::active_tab_snapshot() else {
        fail_here(&tool, "", "", "没有活动标签页".into());
        return;
    };
    if tab_url.starts_with("base://") {
        fail_here(
            &tool,
            &tab_title,
            &tab_url,
            "当前是底座内部页面，请先打开一个网页再使用 Agent 工具".into(),
        );
        return;
    }
    let Some(host) = browser.host() else {
        fail_here(&tool, &tab_title, &tab_url, "标签页尚未就绪".into());
        return;
    };

    // One observer per tab, kept alive in the registrations map.
    {
        let mut regs = registrations().lock().expect("agent regs");
        if !regs.contains_key(&tab_id) {
            let mut observer = AgentObserver::new();
            if let Some(reg) = host.add_dev_tools_message_observer(Some(&mut observer)) {
                regs.insert(tab_id, reg);
            }
        }
    }

    let (method, params, kind) = match &call {
        AgentToolCall::Screenshot => {
            let params = dictionary_value_create().expect("dict");
            params.set_string(
                Some(&CefString::from("format")),
                Some(&CefString::from("png")),
            );
            ("Page.captureScreenshot", params, PendingKind::Screenshot)
        }
        _ => {
            let expression = expression_for(&call);
            let params = dictionary_value_create().expect("dict");
            params.set_string(
                Some(&CefString::from("expression")),
                Some(&CefString::from(expression.as_str())),
            );
            params.set_bool(Some(&CefString::from("returnByValue")), 1);
            params.set_bool(Some(&CefString::from("awaitPromise")), 1);
            ("Runtime.evaluate", params, PendingKind::Evaluate)
        }
    };

    let message_id = next_message_id();
    pending().lock().expect("agent pending").insert(
        message_id,
        Pending {
            tool: tool.clone(),
            kind,
            tab_title: tab_title.clone(),
            tab_url: tab_url.clone(),
            chain_plan_id,
        },
    );
    let mut params = params;
    let sent = host.execute_dev_tools_method(
        message_id,
        Some(&CefString::from(method)),
        Some(&mut params),
    );
    if sent == 0 {
        pending().lock().expect("agent pending").remove(&message_id);
        fail_here(&tool, &tab_title, &tab_url, "CDP 方法发送失败".into());
    }
}

/// JS evaluated in the page for each extraction/interaction tool.
/// Arguments are embedded as JSON literals (never string-spliced raw).
fn expression_for(call: &AgentToolCall) -> String {
    match call {
        AgentToolCall::ExtractText => "(()=>({title:document.title,url:location.href,\
            text:(document.body?document.body.innerText:'').slice(0,20000)}))()"
            .to_string(),
        AgentToolCall::ExtractLinks => "(()=>({title:document.title,url:location.href,\
            links:[...document.querySelectorAll('a[href]')].slice(0,200).map(a=>({\
            text:(a.innerText||'').trim().slice(0,120),href:a.href}))}))()"
            .to_string(),
        AgentToolCall::ExtractTable => "(()=>({title:document.title,url:location.href,\
            tables:[...document.querySelectorAll('table')].slice(0,20).map(t=>({\
            rows:[...t.querySelectorAll('tr')].slice(0,500).map(tr=>\
            [...tr.querySelectorAll('th,td')].map(c=>(c.innerText||'').trim()))}))}))()"
            .to_string(),
        AgentToolCall::Click { selector, text } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "null".into());
            let txt = serde_json::to_string(text).unwrap_or_else(|_| "null".into());
            format!(
                "(()=>{{const sel={sel},txt={txt};let el=null;\
                 if(sel){{try{{el=document.querySelector(sel)}}catch(e){{return{{found:false,error:'选择器无效: '+e.message}}}}}}\
                 if(!el&&txt){{const cands=[...document.querySelectorAll('a,button,[role=button],input[type=submit],input[type=button]')];\
                 el=cands.find(e=>((e.innerText||e.value||'').trim())===txt)\
                 ||cands.find(e=>((e.innerText||e.value||'').trim()).includes(txt));}}\
                 if(!el)return{{found:false,error:'未找到元素'}};\
                 el.scrollIntoView({{block:'center'}});\
                 el.style.outline='3px solid #1a73e8';el.style.outlineOffset='2px';\
                 const info={{found:true,tag:el.tagName.toLowerCase(),\
                 text:(el.innerText||el.value||'').trim().slice(0,120)}};\
                 el.click();return info;}})()"
            )
        }
        AgentToolCall::Fill { selector, value } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            let val = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
            format!(
                "(()=>{{const el=document.querySelector({sel});\
                 if(!el)return{{found:false,error:'未找到输入框'}};\
                 el.scrollIntoView({{block:'center'}});el.focus();\
                 const proto=el.tagName==='TEXTAREA'?HTMLTextAreaElement.prototype:HTMLInputElement.prototype;\
                 const setter=Object.getOwnPropertyDescriptor(proto,'value')?.set;\
                 if(setter)setter.call(el,{val});else el.value={val};\
                 el.dispatchEvent(new Event('input',{{bubbles:true}}));\
                 el.dispatchEvent(new Event('change',{{bubbles:true}}));\
                 return{{found:true,value:el.value}};}})()"
            )
        }
        _ => "null".to_string(),
    }
}

wrap_dev_tools_message_observer! {
    struct AgentObserver {}

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: i32,
            success: i32,
            result: Option<&[u8]>,
        ) {
            let Some(p) = pending().lock().expect("agent pending").remove(&message_id) else {
                return;
            };
            let raw = result
                .map(|b| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default();
            let parsed: serde_json::Value =
                serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
            if success == 0 {
                route_result(p.chain_plan_id, AgentToolResult {
                    tool: p.tool, ok: false, data: serde_json::Value::Null,
                    error: format!("CDP 执行失败: {raw}"),
                    tab_title: p.tab_title, tab_url: p.tab_url,
                });
                return;
            }
            match p.kind {
                PendingKind::Screenshot => {
                    let data = parsed
                        .get("data")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    if data.is_empty() {
                        route_result(p.chain_plan_id, AgentToolResult {
                            tool: p.tool, ok: false, data: serde_json::Value::Null,
                            error: "截图结果为空".into(),
                            tab_title: p.tab_title, tab_url: p.tab_url,
                        });
                        return;
                    }
                    route_result(p.chain_plan_id, AgentToolResult {
                        tool: p.tool,
                        ok: true,
                        data: serde_json::json!({
                            "image": format!("data:image/png;base64,{data}"),
                        }),
                        error: String::new(),
                        tab_title: p.tab_title,
                        tab_url: p.tab_url,
                    });
                }
                PendingKind::Evaluate => {
                    if let Some(exc) = parsed.get("exceptionDetails") {
                        let msg = exc
                            .get("exception")
                            .and_then(|e| e.get("description"))
                            .and_then(|d| d.as_str())
                            .unwrap_or("页面脚本执行异常")
                            .to_string();
                        route_result(p.chain_plan_id, AgentToolResult {
                            tool: p.tool, ok: false, data: serde_json::Value::Null,
                            error: msg, tab_title: p.tab_title, tab_url: p.tab_url,
                        });
                        return;
                    }
                    let value = parsed
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    // Interaction tools report found:false as a soft error.
                    if value.get("found") == Some(&serde_json::Value::Bool(false)) {
                        let msg = value
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("未找到元素")
                            .to_string();
                        route_result(p.chain_plan_id, AgentToolResult {
                            tool: p.tool, ok: false, data: serde_json::Value::Null,
                            error: msg, tab_title: p.tab_title, tab_url: p.tab_url,
                        });
                        return;
                    }
                    route_result(p.chain_plan_id, AgentToolResult {
                        tool: p.tool,
                        ok: true,
                        data: value,
                        error: String::new(),
                        tab_title: p.tab_title,
                        tab_url: p.tab_url,
                    });
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Save extracted data as a bitable base document via the daemon.
// ---------------------------------------------------------------------------

fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// ISO-8601 UTC timestamp without a date crate.
fn iso_now() -> String {
    let secs = (unix_millis() / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.000Z")
}

/// Build a BitableBase document (shape mirrors apps/bitable types)
/// from extracted rows, or from plain text lines when rows is empty.
fn build_base_document(
    title: &str,
    source_url: &str,
    rows: &[Vec<String>],
    text: &str,
) -> (serde_json::Value, usize) {
    let stamp = unix_millis();
    let (headers, data_rows): (Vec<String>, Vec<Vec<String>>) = if rows.len() > 1 {
        (rows[0].clone(), rows[1..].to_vec())
    } else if rows.len() == 1 {
        (
            (0..rows[0].len()).map(|i| format!("列{}", i + 1)).collect(),
            rows.to_vec(),
        )
    } else {
        (
            vec!["内容".to_string()],
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .take(500)
                .map(|l| vec![l.trim().to_string()])
                .collect(),
        )
    };
    let width = headers.len().max(1);
    let field_ids: Vec<String> = (0..width)
        .map(|i| format!("field-agent-{stamp}-{i}"))
        .collect();
    let fields: Vec<serde_json::Value> = (0..width)
        .map(|i| {
            serde_json::json!({
                "id": field_ids[i],
                "name": headers.get(i).cloned().unwrap_or_else(|| format!("列{}", i + 1)),
                "type": "text",
                "width": 200,
                "isPrimary": i == 0,
            })
        })
        .collect();
    let now = iso_now();
    let records: Vec<serde_json::Value> = data_rows
        .iter()
        .enumerate()
        .map(|(ri, row)| {
            let mut values = serde_json::Map::new();
            for (ci, fid) in field_ids.iter().enumerate() {
                values.insert(
                    fid.clone(),
                    serde_json::Value::String(row.get(ci).cloned().unwrap_or_default()),
                );
            }
            serde_json::json!({
                "id": format!("rec-agent-{stamp}-{ri}"),
                "values": values,
                "comments": [],
                "createdAt": now,
                "updatedAt": now,
            })
        })
        .collect();
    let record_count = records.len();
    let table_id = format!("table-agent-{stamp}");
    let view_id = format!("view-agent-{stamp}");
    let doc = serde_json::json!({
        "id": format!("base-agent-{stamp}"),
        "title": if title.is_empty() { "Agent 提取".to_string() } else { title.to_string() },
        "isStarred": false,
        "activeTableId": table_id,
        "members": [{
            "id": "member-me", "name": "我", "role": "所有者",
            "color": "#3370FF", "initials": "我",
        }],
        "tables": [{
            "id": table_id,
            "name": "提取数据",
            "icon": "table",
            "description": format!("由 Agent 从 {source_url} 提取"),
            "fields": fields,
            "records": records,
            "views": [{
                "id": view_id,
                "name": "表格视图",
                "type": "grid",
                "hiddenFieldIds": [],
                "fieldOrder": field_ids,
                "filters": [],
                "filterConjunction": "and",
                "sorts": [],
                "groupByFieldId": null,
                "rowHeight": "medium",
                "freezeFirstCol": true,
                "aggregations": {},
            }],
            "activeViewId": view_id,
        }],
        "trash": [],
        "activityLogs": [],
        "automations": [],
        "updatedAt": now,
    });
    (doc, record_count)
}

fn save_to_bitable(
    title: &str,
    source_url: &str,
    rows: &[Vec<String>],
    text: &str,
) -> Result<serde_json::Value, String> {
    if rows.is_empty() && text.trim().is_empty() {
        return Err("没有可保存的内容，请先提取表格或文本".into());
    }
    let Some(token) = daemon::master_token() else {
        return Err("无法取得 daemon 主令牌（远程 daemon 需设置 JM_MASTER_TOKEN），未保存".into());
    };
    let (doc, record_count) = build_base_document(title, source_url, rows, text);
    let base_id = doc["id"].as_str().unwrap_or_default().to_string();
    let base_title = doc["title"].as_str().unwrap_or_default().to_string();
    let origin = daemon::origin();
    // Agent writes go through a data fork: main data is untouched
    // until the user reviews the diff and merges in Console
    // （分叉审查）; a merged fork can be undone per document.
    let fork_req = serde_json::json!({
        "project": "bitable",
        "title": format!("Agent 存入多维表格「{base_title}」"),
        "op": "doc_put",
        "collection": "bases",
        "id": base_id,
        "document": doc,
    });
    match daemon::http_post_json(
        &origin,
        "/api/forks/agent-write",
        &token,
        &fork_req.to_string(),
    ) {
        Some((status, body)) if status == 200 || status == 201 => {
            let fork_id = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["fork_id"].as_str().map(str::to_string))
                .unwrap_or_default();
            Ok(serde_json::json!({
                "base_id": base_id,
                "title": base_title,
                "records": record_count,
                "fork_id": fork_id,
                "pending_review": true,
            }))
        }
        Some((status, body)) => Err(format!("daemon 写入失败（HTTP {status}）：{body}")),
        None => Err("daemon 无响应，未保存".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_document_from_rows() {
        let rows = vec![
            vec!["名称".into(), "价格".into()],
            vec!["苹果".into(), "5".into()],
            vec!["香蕉".into(), "3".into()],
        ];
        let (doc, count) = build_base_document("价格表", "https://x.test", &rows, "");
        assert_eq!(count, 2);
        assert_eq!(doc["tables"][0]["fields"][0]["name"], "名称");
        assert_eq!(doc["tables"][0]["records"].as_array().unwrap().len(), 2);
        let fid = doc["tables"][0]["fields"][1]["id"].as_str().unwrap();
        assert_eq!(doc["tables"][0]["records"][0]["values"][fid], "5");
    }

    #[test]
    fn llm_plan_parsing_is_strict() {
        // Bare single call = 1-step plan; steps array = chain.
        assert_eq!(
            parse_llm_plan(r#"{"tool":"extract_table"}"#).unwrap().len(),
            1
        );
        let plan = parse_llm_plan(
            r#"{"steps":[{"tool":"extract_table"},{"tool":"save_to_bitable","from_previous":true}]}"#,
        )
        .unwrap();
        assert_eq!(plan.len(), 2);
        assert!(plan[1].is_write());
        assert!(matches!(
            parse_llm_plan("```json\n{\"steps\":[{\"tool\":\"click\",\"text\":\"登录\"}]}\n```")
                .unwrap()[0],
            AgentToolCall::Click { .. }
        ));
        // Illegal tool anywhere, prose, unsupported, empty and
        // oversized plans are all refused whole.
        assert!(parse_llm_plan(r#"{"tool":"run_shell","cmd":"id"}"#).is_err());
        assert!(
            parse_llm_plan(r#"{"steps":[{"tool":"extract_table"},{"tool":"run_shell"}]}"#).is_err()
        );
        assert!(parse_llm_plan("好的，我来帮你提取表格").is_err());
        assert!(parse_llm_plan(r#"{"tool":"unsupported","reason":"不能订票"}"#).is_err());
        assert!(parse_llm_plan(r##"{"tool":"fill","selector":"#a"}"##).is_err());
        assert!(parse_llm_plan(r#"{"steps":[]}"#).is_err());
    }

    #[test]
    fn create_app_intent_detection() {
        assert!(is_create_app_intent("帮我做一个 CRM"));
        assert!(is_create_app_intent("创建一个记账应用，能记录收支"));
        assert!(is_create_app_intent("生成一个习惯打卡工具"));
        assert!(!is_create_app_intent("提取表格"));
        assert!(!is_create_app_intent("帮我把价格表抓下来"));
        assert!(!is_create_app_intent("做一个总结"));
    }

    #[test]
    fn iso_timestamp_shape() {
        let ts = iso_now();
        assert_eq!(ts.len(), 24, "{ts}");
        assert!(ts.ends_with('Z'));
    }
}

// ---------------------------------------------------------------------------
// AI-generated apps: generate -> preview tab -> confirm -> install.
// All daemon calls here carry the master token from the shell
// process; pages never see it. Nothing is saved before the user
// confirms in the sidebar.
// ---------------------------------------------------------------------------

/// "帮我做一个 CRM" / "创建一个记账应用" style intents.
fn is_create_app_intent(text: &str) -> bool {
    let t = text.trim();
    let verb = ["做一个", "做个", "创建", "生成", "开发", "写一个", "做一款"]
        .iter()
        .any(|v| t.contains(v));
    let noun = [
        "应用",
        "APP",
        "app",
        "工具",
        "系统",
        "CRM",
        "crm",
        "软件",
        "小程序",
        "平台",
    ]
    .iter()
    .any(|n| t.contains(n));
    verb && noun
}

/// "改一下…" while an AI app tab is active revises that app.
/// Returns the app id when the active tab is an installed AI app.
fn revise_intent(text: &str) -> Option<String> {
    let t = text.trim();
    let verb = ["改一下", "修改", "改成", "加上", "增加", "添加", "优化一下"]
        .iter()
        .any(|v| t.starts_with(v) || t.contains(&format!("这个应用{v}")));
    if !verb {
        return None;
    }
    let (_, _, url, _) = crate::active_tab_snapshot()?;
    // Installed apps live on their own origin: <app_id>.localhost.
    let authority = url.split("://").nth(1)?.split('/').next()?;
    let app_id = authority.split('.').next()?.to_string();
    if !authority.contains(".localhost") {
        return None;
    }
    let origin = daemon::origin();
    // Only AI apps can be revised; check the registry source.
    daemon::fetch_registry(&origin)
        .into_iter()
        .find(|a| a.id == app_id && a.source == "ai")
        .map(|a| a.id)
}

enum AppAction {
    Draft(Result<serde_json::Value, String>),
    Installed(Result<serde_json::Value, String>),
    Message(Result<String, String>),
}

wrap_task! {
    struct AppActionTask {
        action: std::sync::Arc<Mutex<Option<AppAction>>>,
    }

    impl Task {
        fn execute(&self) {
            let Some(action) = self.action.lock().expect("app action").take() else {
                return;
            };
            match action {
                AppAction::Draft(Ok(data)) => {
                    // Open the sandboxed preview in a new tab; the
                    // sidebar keeps the confirm/discard buttons.
                    if let Some(preview) = data.get("preview_url").and_then(|v| v.as_str()) {
                        // Absolute per-draft origin URL from daemon.
                        crate::create_tab(preview, true);
                    }
                    push_result(&AgentToolResult {
                        tool: "app_draft".to_string(),
                        ok: true,
                        data,
                        error: String::new(),
                        tab_title: String::new(),
                        tab_url: String::new(),
                    });
                }
                AppAction::Installed(Ok(data)) => {
                    crate::push_launcher_state();
                    if let Some(entry) = data
                        .get("app")
                        .and_then(|a| a.get("entry_url"))
                        .and_then(|v| v.as_str())
                    {
                        crate::create_tab(entry, true);
                    }
                    push_result(&AgentToolResult {
                        tool: "app_installed".to_string(),
                        ok: true,
                        data,
                        error: String::new(),
                        tab_title: String::new(),
                        tab_url: String::new(),
                    });
                }
                AppAction::Message(Ok(message)) => {
                    crate::push_launcher_state();
                    push_result(&AgentToolResult {
                        tool: "instruction".to_string(),
                        ok: true,
                        data: serde_json::json!({"message": message}),
                        error: String::new(),
                        tab_title: String::new(),
                        tab_url: String::new(),
                    });
                }
                AppAction::Draft(Err(e))
                | AppAction::Installed(Err(e))
                | AppAction::Message(Err(e)) => {
                    push_result(&AgentToolResult {
                        tool: "app_create".to_string(),
                        ok: false,
                        data: serde_json::Value::Null,
                        error: e,
                        tab_title: String::new(),
                        tab_url: String::new(),
                    });
                }
            }
        }
    }
}

fn post_app_action(action: AppAction) {
    let mut task = AppActionTask::new(std::sync::Arc::new(Mutex::new(Some(action))));
    post_task(ThreadId::UI, Some(&mut task));
}

fn daemon_master_post(
    path: &str,
    body: &serde_json::Value,
    timeout_secs: u64,
) -> Result<serde_json::Value, String> {
    let Some(token) = daemon::master_token() else {
        return Err(
            "无法取得 daemon 主令牌（远程 daemon 需设置 JM_MASTER_TOKEN），AI 生成 APP 不可用"
                .to_string(),
        );
    };
    let origin = daemon::origin();
    let (status, resp) =
        daemon::http_post_json_timeout(&origin, path, &token, &body.to_string(), timeout_secs)
            .ok_or_else(|| "daemon 无响应".to_string())?;
    let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap_or_default();
    if status == 200 || status == 201 {
        Ok(parsed)
    } else {
        let detail = parsed
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or(&resp)
            .to_string();
        Err(format!("{detail}（HTTP {status}）"))
    }
}

/// Generate a draft app (or revision) and open its preview.
pub fn create_app(prompt: &str, revise_app_id: Option<String>) {
    push_result(&AgentToolResult {
        tool: "instruction".to_string(),
        ok: true,
        data: serde_json::json!({
            "message": if revise_app_id.is_some() {
                "AI 正在生成修订版，完成后打开预览，确认后才保存…"
            } else {
                "AI 正在生成应用，完成后打开预览，确认后才保存…"
            },
        }),
        error: String::new(),
        tab_title: String::new(),
        tab_url: String::new(),
    });
    let prompt = prompt.to_string();
    std::thread::spawn(move || {
        let body = serde_json::json!({
            "prompt": prompt,
            "revise_app_id": revise_app_id,
        });
        let result = daemon_master_post("/api/apps/generate", &body, 300);
        post_app_action(AppAction::Draft(result));
    });
}

pub fn install_draft(draft_id: &str) {
    let draft_id = draft_id.to_string();
    std::thread::spawn(move || {
        let result = daemon_master_post(
            &format!("/api/apps/drafts/{draft_id}/install"),
            &serde_json::json!({}),
            30,
        );
        post_app_action(AppAction::Installed(result));
    });
}

pub fn discard_draft(draft_id: &str) {
    let draft_id = draft_id.to_string();
    std::thread::spawn(move || {
        // DELETE via the POST helper is not possible; use a raw
        // request through the same master-token channel.
        let result = daemon_master_delete(&format!("/api/apps/drafts/{draft_id}"))
            .map(|_| "已放弃草稿，未保存任何内容。".to_string());
        post_app_action(AppAction::Message(result));
    });
}

pub fn rollback_app(app_id: &str) {
    let app_id = app_id.to_string();
    std::thread::spawn(move || {
        let result = daemon_master_post(
            &format!("/api/apps/{app_id}/rollback"),
            &serde_json::json!({}),
            30,
        )
        .map(|v| {
            let version = v
                .get("app")
                .and_then(|a| a.get("version"))
                .and_then(|x| x.as_str())
                .unwrap_or("?");
            format!("已回滚到上一版（v{version}），数据不受影响，刷新应用页即可。")
        });
        post_app_action(AppAction::Message(result));
    });
}

fn daemon_master_delete(path: &str) -> Result<(), String> {
    use std::io::{Read, Write};
    let Some(token) = daemon::master_token() else {
        return Err("无法取得 daemon 主令牌".to_string());
    };
    let origin = daemon::origin();
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .ok_or("daemon 地址不合法")?
        .trim_end_matches('/');
    let mut stream =
        std::net::TcpStream::connect(authority).map_err(|e| format!("daemon 无响应：{e}"))?;
    let req = format!(
        "DELETE {path} HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    if raw.starts_with("HTTP/1.1 204") || raw.starts_with("HTTP/1.1 200") {
        Ok(())
    } else {
        Err(format!(
            "放弃草稿失败：{}",
            raw.lines().next().unwrap_or("")
        ))
    }
}
