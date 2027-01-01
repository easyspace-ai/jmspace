---
name: jmspace
description: 为 jmspace 本地应用底座创建/改版 APP 并通过 MCP 提交安装，或读写 APP 数据、提议定时任务。当用户让你做一个工具/CRM/记录类应用装到 jmspace，或操作 jmspace 里的数据时使用。
---

# jmspace：给本地应用底座写 APP

jmspace 是一个本地软件底座：小工具 APP（笔记、多维表格、待办、你写的 CRM…）
装在里面运行，数据存在本机、按 APP 隔离。你通过 MCP 工具 `jmspace` 与它交互。

## 先决条件

- 用户已打开 jmspace（或单独运行 jm-daemon），且在 **设置 → MCP 区打开了开关**。
  工具返回「MCP 访问未开启」时，把这句话转告用户，不要重试。
- 工具返回连不上 daemon 时，让用户先打开 jmspace。

## 工具与审批原则（重要）

| 工具 | 作用 | 生效方式 |
|---|---|---|
| `list_apps` | 列已装 APP 与已批准权限 | 只读，直接执行 |
| `app_status` | 查某 APP 安装/批准状态、待批准提交 | 只读 |
| `read_data` | 读 project 的 KV / collections | 只读 |
| `list_tasks` | 列定时任务 | 只读 |
| `submit_app` | 提交你写好的 APP | **待批准**：用户在设置→MCP 区批准后才安装 |
| `write_data` | 写 KV / 文档到数据分叉 | **待批准合并**：主数据不变，用户看 diff 批准才生效，可 undo |
| `create_task` | 提议建定时任务 | **待批准**：批准后才创建 |

写操作提交后，明确告诉用户去 **jmspace 设置 → MCP 区** 查看并批准，
然后用 `app_status` / `read_data` 确认结果。不要声称已经装好/写好。

## 写一个 APP（submit_app）

提交 `{manifest, html}` 两部分。示例见 `examples/crm.html`（可直接改）。

manifest 字段：

```json
{
  "id": "crm",
  "name": "客户管理",
  "description": "一句话描述",
  "icon": "🤝",
  "color": "#1a73e8",
  "permissions": ["data.collections"]
}
```

- `id`：小写字母开头，只含小写字母/数字/连字符。不能与内置 APP
  （notes/bitable/todo）同名。同 id 已装 APP = 改版：旧版自动备份可回滚，
  **集合名与已有文档字段必须保持兼容**，只能新增字段/功能。
- `permissions` 只选最小集，只能从这四个里选：
  `data.collections`（文档数据，绝大多数 APP 只需要它）、
  `data.kv`（键值）、`files`（文件上传）、`ai.chat`（AI 网关）。
  不能声明 `functions`/`tasks`——提交会被拒绝。
- 版本号不用填，底座自动给（新 APP 0.1.0，改版递增）。

html 硬性规范（静态检查，违反直接拒绝并返回原因）：

- 完整单文件页面：内联 `<style>` 和 `<script>`，≤200KB。
- **禁止任何外部资源**：无 CDN、外链脚本/样式/字体/图片，
  页面里不能出现 `http://` 或 `https://` 字样（注释里也不行）。
- 禁止 `eval(`、`new Function`、`document.write`、`localStorage`、
  `sessionStorage`、`document.cookie`、`XMLHttpRequest`、`WebSocket`、
  `sendBeacon`、动态 `import(`、CSS `@import` / `url(`、
  `window.parent` / `window.top`。
- 数据必须存底座，不能存浏览器本地。页面打开时底座已注入
  `window.__JM_APP__ = {appId, project, token, permissions}`。
- 渲染用户输入必须转义 HTML。界面中文、简洁，打开即加载已有数据，
  增删改查功能完整可用。

## 数据 API（APP 页面内用 fetch 调同源相对路径）

每个请求带 `authorization: 'Bearer ' + window.__JM_APP__.token`，
project 取 `window.__JM_APP__.project`，不要写死。

collections（需要 `data.collections` 权限）：

```
GET    /api/projects/{project}/collections/{集合名}        -> {documents: [...]}
POST   /api/projects/{project}/collections/{集合名}        body: 带字符串 id 的 JSON 文档
PUT    /api/projects/{project}/collections/{集合名}/{id}   body: 完整文档（覆盖）
DELETE /api/projects/{project}/collections/{集合名}/{id}
```

KV（需要 `data.kv` 权限）：

```
GET    /api/projects/{project}/kv/{key}    -> {key, value}
PUT    /api/projects/{project}/kv/{key}    body: {"value": <任意 JSON>}
DELETE /api/projects/{project}/kv/{key}
GET    /api/projects/{project}/kv          -> {keys: [...]}
```

AI 网关（需要 `ai.chat` 权限，模型由底座配置，密钥不在页面）：

```
POST /api/ai/chat  body: {"messages":[{"role":"user","content":"..."}]}
                   -> {"content": "...", "model": "..."}
```

## 读写已有数据（read_data / write_data）

- project = 已装 APP 的 id（先 `list_apps` 确认），或 `playground` 沙盒。
- `read_data {project, kind:"kv"}` 列 key；加 `key` 读值。
  `read_data {project, kind:"collection", collection:"customers"}` 列文档；
  加 `id` 读单个。
- `write_data` 的 op：`kv_put {key, value}`、`kv_delete {key}`、
  `doc_put {collection, id?, document}`、`doc_delete {collection, id}`。
  写入先进数据分叉（主数据不变），返回 `fork_id` 与 diff；后续写入带
  `fork_id` 追加到同一分叉，用户一次审查合并。`read_data` 带 `fork_id`
  读分叉视图。提醒用户在设置→MCP 区或 Console「分叉审查」批准合并；
  批准前不要假设已生效。合并冲突（分叉期间主数据被改）时批准会失败，
  需用户在 Console 选分叉覆盖或保留主数据。

## 定时任务（create_task）

```json
{
  "project": "bitable",
  "job": {
    "name": "每小时统计",
    "kind": "function",
    "schedule": { "interval_secs": 3600 },
    "params": { "function": "statsSnapshot" }
  }
}
```

- `kind:"function"` 调 APP 后端 `base.schedule` 处理函数；
  `kind:"crawl"` 抓网页：`params: {"url": "...", "collection": "prices"}`，
  目标域名须在 APP manifest 的 fetch_hosts 白名单内。
- schedule 二选一：`cron`（5 段，`schedule.timezone` IANA 时区墙钟，不填为 daemon 系统时区）或 `interval_secs`；可选 `max_retries`/`retry_backoff_secs`/`timeout_secs`。
- 同样待批准；运行时底座复检 APP 的 `tasks` 权限，
  APP 没声明 tasks 的任务批准了也不会跑——先确认 `list_apps` 里该 APP 的权限。

## 常见校验失败与修法

| 报错 | 修法 |
|---|---|
| 包含被禁止的内容：外部地址 | 删掉所有 http/https 字样，资源全部内联 |
| 外链脚本 / 外链样式 | 把 JS/CSS 内联进单文件 |
| localStorage | 改走 collections/KV API |
| 没有使用底座数据 API | 页面须引用 `window.__JM_APP__` 且调用 `/api/projects/...` |
| 声明了不允许的权限 | 只留 data.kv/data.collections/files/ai.chat |
| app id 不合法 / 与内置冲突 | 换小写 id，避开 notes/bitable/todo |
| MCP 访问未开启 | 让用户去设置→MCP 区打开开关 |
| project 不是已安装 APP | 先 list_apps；新 APP 先 submit 并等批准 |
