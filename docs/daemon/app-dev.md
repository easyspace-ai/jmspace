# APP 开发指南

APP = `manifest.json` + 静态前端 + 可选 `functions/*.js`
后端函数。前端经 SDK 或直接 fetch 调 daemon 数据 API，
令牌由 daemon 注入页面，你不用管鉴权头。

## 快速脚手架

```sh
# 单文件零构建模板（manifest + index.html，手写 fetch）
create-jm-app my-app --name 我的应用
# Vite + TypeScript + SDK 模板（含 functions 示例）
create-jm-app my-app --template project
```

`create-jm-app` 随 `@jmspace/sdk` 提供。产出的目录在
启动器「安装 APP」或 `POST /api/apps/import` 导入，
批准权限后即可打开。app id 规则：小写字母开头、
小写字母/数字/`-`、2–64 字符（导入时禁大写、不得与
内置 APP 冲突）。

## manifest 字段全表

除 `id`/`name` 外全部可选：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | string 必填 | APP/project id，数据隔离边界 |
| `name` | string 必填 | 显示名（导入校验 ≤60 字） |
| `version` | string | 版本，商店更新按点分数字比较 |
| `description` | string | 描述；建议逐项写清权限用途，审批时给用户看 |
| `entry` | string | 入口页，默认 `index.html` |
| `permissions` | string[] | 申请的能力权限，见下表 |
| `icon` / `color` | string | 启动器图标（emoji/短字形）与强调色 |
| `fetch_hosts` | string[] | 函数 `base.fetch` 与 crawl 任务的出站白名单，精确 host 或 `host:port`；空=无出站 |
| `schedules` | array | 声明式定时任务，见下 |
| `static` | bool | 零构建：目录本身即 web 根；false 时只服务 `dist/`（`dist/index.html` 存在时优先） |
| `require_auth` | bool | 数据 API 需终端用户登录（Console 设置可覆盖） |
| `ai_profiles` | string[] | 允许选用的命名 AI profile；空=只能用默认 |
| `public_functions` | string[] | 免令牌函数路由前缀（如 `["inbound/"]`），handler 须自鉴权 |
| `source` / `origin` | string | 来源标注，**由 daemon 安装时盖章**，包内写了也不算数 |

`manifest.json` 与 `functions/` 永不对外服务。

### 权限表

| 权限 | 给什么 |
|---|---|
| `data.kv` | KV 读写 |
| `data.collections` | 文档 collections/查询/搜索/Realtime |
| `files` | 文件上传下载 |
| `ai.chat` | AI 网关 |
| `functions` | 后端函数路由 |
| `tasks` | 任务 API + schedules |
| `data.backup` | 项目备份/恢复/WebDAV |
| `webhooks` | Webhook 订阅/触发 |
| `mail.send` | 发邮件 |

只声明用到的：权限越少，审批越容易，令牌被盗影响面越小。
旧名 `kv`/`collections`/`ai` 自动归一，但请写新名。

### schedules 声明

```json
"schedules": [
  {"name":"daily-stats","kind":"function","cron":"0 9 * * *",
   "timezone":"Asia/Shanghai","max_retries":2,
   "params":{"function":"statsSnapshot"}}
]
```

字段：`name`（同步键）、`kind`（`function` 默认或 `crawl`）、
`cron` 与 `interval_secs` 二选一、`timezone`、
`max_retries`（0–10）、`retry_backoff_secs`、`timeout_secs`、
`params`。daemon 幂等同步：改声明即改任务，删声明即删
任务；无 `tasks` 批准则整表跳过。manifest 任务在
Console/API 只能启停，不能改内容。

## 前端与 SDK

daemon 托管页注入 `window.__JM_APP__={appId,project,token,
permissions,requireAuth}`。用 SDK 最省事：

```js
import { createClient } from "@jmspace/sdk";
const base = createClient({ project: window.__JM_APP__.project });
const customers = base.collection("customers");
await customers.create({ name: "张三", city: "上海" });
const { documents } = await customers.query({
  where: [{ field: "city", op: "eq", value: "上海" }],
});
```

SDK 面：`kv`、`collection`（list/get/put/create/delete/
query/search）、`files.upload`、`auth`（register/login/me/
OAuth/验证/找回）、`realtime.subscribe`、`tasks`、`fn`、
`ai`（chat/chatStream/status）、`backup`、`webhooks`、`mail`、
`health`。失败统一抛 `JmError{status,code,body}`。完整
类型与示例见 [SDK 说明](../../packages/sdk/README.md)。
不引 SDK 也可以直接 fetch `/api/projects/<id>/…` 并带
`Authorization: Bearer <__JM_APP__.token>`。

注意：能力令牌在页面里，**不要把主令牌/API key 写进
前端**；敏感逻辑放后端函数。`require_auth` 开启时先走
`base.auth.login` 再调数据。

## 后端函数

`functions/*.js` 顶层文件按文件名排序加载，热重载。
QuickJS 沙盒：每请求新 context、无文件系统/进程/require/
原生 fetch，唯一宿主面是同步 `base` 对象；**handler 必须
同步，返回 Promise 是错误**。限额：5s（`JM_FN_TIMEOUT_MS`）、
内存 64 MiB、请求体 1 MiB。

```js
// functions/hello.js
base.route("GET", "/hello", (req) => ({ message: "你好" }));
base.route("POST", "/inbound/:baseId", (req) => {
  // public_functions 前缀免令牌时，务必自校验
  if (req.headers["x-inbound-token"] !== "...") {
    return { status: 403, body: { error: "bad token" } };
  }
  return { ok: true };
});
base.schedule("statsSnapshot", (payload) => {
  base.kv.set("stats:latest", { at: Date.now() });
  return { done: true };
});
```

- `req = {method,path,query,params,headers,body,rawBody}`
  （authorization/cookie 头已剔除）。返回：普通值→200 JSON；
  字符串→text/plain；恰 `{status,body}`→显式状态；
  null→204。
- 能力 API（各查权限）：`base.kv`、`base.collection(name)`
  （含 query/search）、`base.ai.chat`、`base.mail.send`、
  `base.webhook.trigger`、`base.log`、`base.user`
  （登录用户或 null）、`base.appId/project`。
- 出站：`base.fetch(url,opts)` 与流式
  `base.fetchStream(url,opts,onChunk)`，仅 `fetch_hosts`
  白名单、不跟随重定向、5s 超时。
- 共享模块：入口文件用 ES module `import` 相对路径
  （`./lib/util.js` 或 `lib/` 简写，`.js` 可省），只能在
  `functions/` 内；循环依赖报错。旧式无 import 文件按
  共享全局脚本求值。

⚠️ 已知限制：函数只从**内置 apps 目录**
（`--apps-dir/<app>/functions/`）加载；导入/商店/AI/MCP
安装到用户区的 APP 即使声明 `functions`，其函数文件目前
不被加载（定时函数同）。需要后端函数的 APP 请随内置
目录部署，或等此限制解除。

## 上架与分发

- **精选商店**：目录编译进 daemon 二进制
  （`crates/jm-daemon/store/catalog.json` + 单文件模板），
  无远程投稿 API；上架 = 改仓库加条目+模板、重新发版。
  精选 APP 只能是单文件静态前端（权限在条目里声明）。
- **URL 分发**：把 APP 目录打 zip（根或唯一顶层文件夹含
  `manifest.json`，≤64 MiB、≤2000 文件，跳过
  `.git`/`node_modules`），托管到 https，用户在商店页
  粘贴 URL 安装。
- **GitHub 分发**：仓库根放 `manifest.json` 与构建产物
  （`dist/` 需提交或用 static 单文件），用户填
  `owner/repo[@ref]` 安装。
- 三条渠道同一安装漏斗：校验 manifest、旧版备份、
  **不自动批准权限**——用户批准后才生效，更新新增权限
  保持待批准。`version` 递增会被识别为可更新。

## AI 生成 APP

侧边栏说一句「帮我做一个 CRM」即可生成单文件 APP：
草稿预览（数据即正式数据）→ 确认安装 → 可修订/回滚。
硬限制：纯前端单文件、权限仅
`data.kv/data.collections/files/ai.chat`、无外部资源/
本地存储、严格 CSP。外部 AI 经 MCP `submit_app` 走同一
校验 + 待批准队列。适合快速做小工具，复杂应用请走
正常开发+导入。
