# jmspace

本地应用底座 monorepo：浏览器外壳 + 可独立部署的 BaaS 后端 +
无头执行层 + APP SDK。一个 repo、多个 crate，边界按未来拆 repo
的线画（依赖纪律见下）。

```
jmspace/
  crates/
    jm-contracts/  # 协议与共享类型：manifest、桥命令、Daemon API（无业务逻辑）
    jm-daemon/     # BaaS 后端，独立二进制，可脱离浏览器部署到服务器
    jm-shell/      # CEF 浏览器外壳（纯 Rust 宿主 + Chromium 视图）
    jm-headless/   # 无头执行层（HTTP 抓取/提取引擎，Obscura 接入点）
    jm-mcp/        # stdio MCP server：外部 AI 接入（薄翻译层，连 daemon）
  packages/sdk/    # JS SDK，APP 开发者面对的契约
  skills/jmspace/  # 给外部 AI 的 Skill（APP 规范 + 示例模板）
  apps/            # 内置 APP（notes / bitable / todo）
  docs/ scripts/   # 验证记录与 CDP 脚本
```

依赖纪律：`jm-daemon` 只依赖 `jm-contracts`，绝不依赖
`jm-shell`；`jm-shell` 只经 HTTP/WS 协议连 Daemon，不链接其
内部代码；APP 只依赖 SDK 契约。三种部署形态：本地外壳+本地
Daemon、只跑 Daemon 二进制在服务器（普通浏览器访问 APP）、
本地外壳连远程 Daemon。

当前能力：基础浏览器 + Daemon 通用能力（KV / collections 文档 /
files / 静态 APP 托管）+ 内置 APP（笔记 / 多维表格 / 待办）+
底座一体化（外壳自动拉起/守护 Daemon、APP 注册表、能力令牌鉴权
与权限复检、每 APP 独立 origin、安装/审批/卸载）+ Agent 侧边栏
经 CDP 操作标签页 + AI 网关（侧边栏自然语言指令、AI 实时创建
APP）+ JS 自定义路由/函数（QuickJS 沙箱）+ 任务引擎
（cron/间隔定时函数与爬虫任务）+ MCP 外部 AI 接入
（提交 APP/读写数据/建任务，写操作待批准）+ 三平台打包。

**文档**：[jm-daemon 文档站](docs/daemon/index.md)——
[快速开始](docs/daemon/quickstart.md) ·
[核心概念](docs/daemon/concepts.md) ·
[API 参考](docs/daemon/api-reference.md) ·
[Console 指南](docs/daemon/console.md) ·
[部署与运维](docs/daemon/deploy-ops.md) ·
[APP 开发指南](docs/daemon/app-dev.md) ·
[FAQ](docs/daemon/faq.md)
（路由覆盖与链接完整性由 `scripts/check_docs.py` 校验）。

## 安装运行（最终用户）

从 CI artifact 或本地打包产物拿到对应平台的包，解压即用，
不需要 Rust/bun：

| 平台 | 包 | 运行 |
|---|---|---|
| macOS (Apple Silicon) | `jmspace-<版本>-macos-arm64.dmg` / `jmspace.app` | 拖进「应用程序」双击打开 |
| Windows x64 | `jmspace-<版本>-windows-x64.zip` | 解压后运行 `base-shell.exe` |
| Linux x64 | `jmspace-<版本>-linux-x86_64.tar.gz` | 解压后运行 `./jmspace.sh` |

包内含外壳、jm-daemon、内置 APP（笔记/多维表格/待办）与 CEF
运行时。打开后启动器三张卡片即可用；数据存在每用户数据目录
（macOS `~/Library/Application Support/jmspace`、Windows
`%APPDATA%\jmspace`、Linux `~/.local/share/jmspace`），不在
安装目录里，升级/重装不丢数据，备份拷走整个数据目录即可。

首次使用 AI 功能：在「设置」页（工具栏齿轮 / 启动器卡片 / 地址栏 `base://settings`）里填接口地址、模型名、
API 密钥保存即可（本地 Ollama 填 `http://127.0.0.1:11434/v1` +
模型名、密钥留空）。密钥只存数据目录 `ai.json`（0600），不进
任何 APP 页面。

未签名说明：当前包未做代码签名/公证。macOS 首次打开可能被
Gatekeeper 拦，右键点 app 选「打开」，或
`xattr -dr com.apple.quarantine jmspace.app`；Windows SmartScreen
会提示未知发布者，选「仍要运行」。签名/公证/自动更新尚未做。

## 开发者一体化运行

```sh
cargo build --workspace
cd apps/bitable && bun install && bun run build && cd ../..
# 启动外壳即可：它会检测 127.0.0.1:8787，未运行则自动拉起
# 同目录/target 下的 jm-daemon，等 /health 通过再开启动器；
# 启动器卡片来自 daemon 的 APP 注册表（GET /api/apps）。
# 外壳退出时只终止自己拉起的 daemon，外部已运行的不动。
./target/bundle/base-shell   # 打包方式见下方各平台步骤
```

相关环境变量：`JM_DAEMON_URL`（指向远程 daemon 时不拉起本地）、
`JM_DAEMON_BIN`（jm-daemon 二进制路径）、`JM_APPS_DIR`、
`JM_DATA_DIR`（不设则用上面的每用户数据目录；开发时想隔离可
设 `JM_DATA_DIR=./jm-data`）。daemon 找不到/启动失败时启动器
页顶部会显示明确错误与排查指引，不会白屏；设置区同时显示
版本、数据目录与内置 APP 目录位置。

## 打包

```sh
bash scripts/package.sh          # Linux: dist-package/*.tar.gz
bash scripts/package-macos.sh    # macOS: dist-package/jmspace.app
bash scripts/package-macos.sh --dmg
pwsh scripts/package-windows.ps1 # Windows: dist-package/*.zip
```

脚本自动 release 构建、bun 构建 bitable 前端（缺 dist 明确
报错）、组装 shell+daemon+内置 APP+CEF 运行时。`SKIP_BUILD=1`
复用已有 `target/release`，`SKIP_BITABLE_BUILD=1` 复用已有
dist（仍校验存在）。CI（`.github/workflows/ci.yml`，副本在
`docs/ci.yml.txt` 需手动放进 workflow 目录才生效）在三平台
构建+测试+打包并上传 artifact。

## jm-daemon（独立部署）

```sh
cargo run -p jm-daemon -- --addr 127.0.0.1:8787 --apps-dir apps
# 数据目录默认每用户目录（见上），--data-dir / JM_DATA_DIR 可覆盖；
# 或环境变量 JM_DAEMON_ADDR / JM_DATA_DIR / JM_APPS_DIR
curl http://127.0.0.1:8787/health
curl http://127.0.0.1:8787/api/apps   # APP 注册表（manifest 扫描）
```

每项目一个 SQLite 文件（`<data-dir>/projects/<project>.db`），
物理隔离。APP 侧用 `packages/sdk` 的 `createClient({project})`。

jm-daemon 是独立 BaaS 项目（对照 Forkbase/Appwrite 的功能面与
缺失项排序见 `docs/daemon-baas-roadmap.md`），浏览器外壳只是它
的一个集成客户端。**管理后台 Console** 由 daemon 自己托管在
`/console`：主令牌登录换 HttpOnly session（CSRF 防护、登录限速），
含总览、数据浏览器（KV/collections/文件）、用户管理、APP
批准/卸载、任务、备份、统一日志（请求/函数/任务/MCP/认证/备份
事件，环形保留 `JM_LOG_MAX_ROWS` 默认 5 万条，脱敏不记令牌与
请求体；主令牌也可 `GET /api/logs?level=&source=&project=&q=`，
SDK 不暴露日志）、MCP 待批准/审计、AI 配置。
**Realtime**：`GET /api/projects/<p>/realtime?collections=a,b`
SSE 变更流（文档/KV 增删改，按 project+`data.collections`/
`data.kv` 权限与 collection 过滤，事件带新文档内容；
`Last-Event-ID`/`?since=` 从 2048 条内存环补发，窗口已过先发
`resync` 事件；15 秒心跳；慢消费者队列满即断开、靠重连补发；
写请求带 `x-jm-client-id` 时事件回带 `origin` 供回声抑制）。
SDK `base.realtime.subscribe({collections, onEvent, onResync})`
自动重连，多维表格已接入跨窗口实时刷新。服务器部署（systemd/Docker/
反向代理/通配 DNS 与单域回退 `--single-domain` 的取舍）见
`docs/deploy-daemon.md`。

### 鉴权（默认开启）

- **主令牌**：首次启动生成，存 `<data-dir>/master-token`（0600），
  全权限，用于独立部署/SDK/管理工具：
  `curl -H "Authorization: Bearer $(cat jm-data/master-token)" ...`
- **APP 能力令牌**：由主令牌 + app_id + manifest 权限集派生，
  daemon 托管 APP 的 index 页时注入 `window.__JM_APP__.token`；
  数据 API 每次复检：APP 令牌只能访问自己 project、只能用
  manifest 声明的权限（`data.kv` / `data.collections` / `files` /
  `ai.chat`），
  越权 403，无/错令牌 401。文件 URL 可用 `?token=`（供 `<img>`）。
- **Host 校验**：只接受 loopback 或 `--allowed-hosts a,b`
  （`JM_ALLOWED_HOSTS`）的 Host 头，防 DNS rebinding。服务器
  部署到域名下时需配 `--allowed-hosts`。
- **CORS**：默认不开（APP 与 daemon 同源）。独立 SDK 跨域时
  `--cors-origins https://your.app`（`JM_CORS_ORIGINS`）精确
  白名单，永不允许 credentials。
- **限流与安全头**：API 按 IP/project/凭证三维度限流
  （默认各 3000/分钟，`JM_RATE_LIMIT_*_PER_MIN` 可调，超限
  429）；所有响应带 nosniff/Referrer-Policy/Permissions-
  Policy/X-Frame-Options，APP 页带同源 CSP；请求体全局
  4MiB 上限（文件上传 32MiB、备份导入 512MiB）。
  审计见 `docs/security-audit-2027-01-01.md`。
- **开发逃生口**：`--no-auth` 显式关闭鉴权（默认开，不要在
  部署环境使用）。

### AI 网关

模型配置只存在 daemon，密钥永不下发到页面。最简单的配法是
「设置」页（`base://settings`）表单（另有「测试连接」一键验证）（经外壳写 `<data-dir>/ai.json`，0600，
保存即生效，密钥不回显）。也可以手动配（环境变量优先，
改文件即生效、无需重启 daemon）：

```sh
# 方式一：<data-dir>/ai.json（保持 0600；daemon 首次启动会生成 ai.example.json 参考）
cat > jm-data/ai.json <<'EOF'
{ "base_url": "http://127.0.0.1:11434/v1", "model": "qwen2.5:7b", "api_key": "", "timeout_secs": 60 }
EOF
chmod 600 jm-data/ai.json
# 方式二：环境变量（云模型把 base_url/api_key 换成服务商的即可）
JM_AI_BASE_URL=https://api.deepseek.com/v1 JM_AI_MODEL=deepseek-chat JM_AI_API_KEY=sk-... cargo run -p jm-daemon
```

- `GET /api/ai/status`：是否配置、模型名、来源 origin（不含密钥）。
- `GET/POST /api/ai/config`（主令牌专属）：设置表单读写
  base_url/model（密钥只写不读，空密钥保留旧值）。
- `POST /api/ai/chat`：`{messages, temperature?, max_tokens?, profile?}` →
  `{content, model}`。未配置返回 503 并说明配法，上游超时 504、
  上游错误 502。
- `POST /api/ai/chat/stream`：同上入参，SSE 真流式透传上游增量：
  `event: start` → `event: delta`（`{delta}`）→ `event: done`
  （`{content, model, profile, usage}`）或 `event: error`；
  客户端断开即取消上游生成。SDK：`base.ai.chatStream(messages,
  {onDelta})`；侧边栏规划与多维表格简报已走真流式。
- 多模型 profile：ai.json 可加 `profiles: [{name, base_url, model,
  api_key}]` 与 `default_profile`（Console AI 页可编辑）；顶层配置
  是名为 `default` 的 profile，`JM_AI_*` 环境变量只覆盖它。APP
  默认只能用默认 profile，用其他 profile 须在 manifest
  `ai_profiles` 里声明。
- 用量统计：每次网关调用（流式/非流式、成功/失败）落
  system.db `ai_usage`（project/profile/模型/延迟/token，上游
  usage 优先、无则估算并标注）；Console AI 页看近 7 天总量、
  成功率、按 APP/profile 分解与日趋势。
- 权限：APP 令牌须在 manifest 声明 `ai.chat`，每次复检；主令牌全通。
  SDK：`base.ai.chat(messages)` / `base.ai.chatStream(...)` /
  `base.ai.status()`。
- 侧边栏自然语言指令：已知句式本地解析不花模型调用；未知指令经
  网关产出工具调用 JSON，严格校验后执行，写操作（点击/填写/保存）
  先在侧边栏确认。

### 设置页与 Playground

- **设置** `base://settings`（工具栏齿轮、启动器卡片、地址栏均可达）：
  通用（版本/数据目录/内置 APP 目录/daemon 状态与谁拉起的）、AI 模型
  表单 + 测试连接、APP 管理（来源/版本/已批准权限、批准、卸载）、
  任务只读列表（调度/下次运行/最近状态；数据经桥由宿主主令牌通道取，
  主令牌不进页面）。启动器只保留入口卡片。
- **Playground** `base://playground`（工具栏 `</>`、启动器卡片）：
  左侧 JS 编辑器（行号/Tab 缩进/语法高亮/括号匹配与自动闭合），
  右侧输出控制台（console.log/返回值/错误/耗时，数组对象自动
  表格渲染可切 JSON）+ 请求历史（每次 base 调用的方法/路径/
  状态/耗时，可回放），Cmd/Ctrl+Enter 运行、Cmd/Ctrl+S 存片段。
  代码在 async 作用域执行，可用 SDK 形态的 `base`（kv/collection/
  files/ai（含 chatStream）/fn/tasks/backup/auth/realtime/
  webhooks/mail/health）。
  目标 project 默认 `playground` 沙盒（全套数据权限、与真实 APP 隔离），
  也可选已装 APP 的 project——用其已批准权限，顶部横幅明示当前
  project 与权限，选真实 APP 时有警告。调用经桥由宿主代理：
  能力令牌只在宿主进程（daemon 主令牌专属
  `POST /api/playground/token` 解析），页面连能力令牌都拿不到，
  且宿主限制路径只能是所选 project 的 API / AI 网关 / health。
  内置示例一键载入运行：健康检查、KV、collections、字段查询/
  全文搜索、文件、AI 对话与流式+用量、用户认证、Realtime、
  Webhook/邮件、项目备份、API Key 说明、bitable `/fn/stats`
  （自动切 bitable）、任务（重试/超时/cron 时区/update）。
  代码可保存为命名片段（playground 沙盒 KV，重启仍在），
  支持搜索、重命名、导出/导入 JSON。
- `GET /api/jobs`（主令牌专属）：跨 project 任务列表 + 最近运行状态，
  供设置页只读展示；APP 令牌仍走每 project 的 jobs 路由。

### JS 自定义路由/函数（PocketBase 式后端扩展）

APP 在 manifest 声明 `functions` 权限后，可带后端 JS：
`apps/<id>/functions/*.js`，daemon 用 QuickJS 沙箱执行，路由挂
`/api/projects/<project>/fn/<path>`（与数据 API 同形，APP 令牌
只能调自己 project 的函数，主令牌全通；改文件即热重载，无需
重启 daemon）。

```js
// apps/bitable/functions/stats.js
base.route("GET", "/stats", (req) => {
  const bases = base.collection("bases").list();
  return { bases: bases.length };
});
base.route("POST", "/inbound/:baseId", (req) => {
  // req: {method, path, query, params, headers, body, rawBody}
  // 返回值：对象->JSON 200，字符串->文本，null->204，
  // {status, body}->显式状态码。handler 必须同步。
  return { status: 201, body: { ok: true } };
});
```

沙箱能力 API（全部同步，每次调用按 manifest 权限复检，只限
自己 project）：`base.kv.get/set/delete/keys`（`data.kv`）、
`base.collection(name).list/get/put/create/delete`
（`data.collections`）、`base.ai.chat(messages, opts?)`
（`ai.chat`，经 AI 网关）、`base.log(...)`、`base.fetch(url, opts?)`
——仅 manifest `fetch_hosts` 白名单域名（精确 host 或 host:port，
不跟随重定向，5s 超时）。上下文里没有文件系统、进程、
`require`、原生 `fetch`。限额：JS 执行默认 5s 超时
（`JM_FN_TIMEOUT_MS` 可调，死循环 504）、64MiB 内存、512KiB 栈；
函数抛错返回 500 带错误信息，不影响 daemon。前端调用走 SDK
`base.fn("/stats")` / `base.fn(path, {method, body, headers})`。
示例见 `apps/bitable/functions/stats.js`（统计 + 入站 webhook）。

共享模块：入口文件用 `import`/`export` 即按 ES module 执行，
可相对导入本 APP `functions/` 内的文件（惯例放
`functions/lib/*.js`，`import { x } from "./lib/util.js"`，
`.js` 可省，`lib/util.js` 简写亦可）。loader 拒绝绝对路径、
裸包名与逃出 `functions/` 的路径（含符号链接），静态循环
依赖直接报错并给出链路；无 import/export 的旧文件仍按脚本
执行。入口与 lib 改动都热重载。流式抓取：
`base.fetchStream(url, {maxBytes, chunkBytes}, (text, i) => ...)`
与 `base.fetch` 同白名单/超时，分块回调保序，返回
`{status, bytes, chunks, truncated}`，`maxBytes` 默认 1MiB、
上限 16MiB，超限截断并置 `truncated: true`。每次函数执行
（HTTP 路由/定时 handler）写入统一日志（source `function`，
含耗时与成败），Console 日志页可查。

### 任务引擎（定时 / 爬虫任务）

daemon 内置任务引擎，任务与运行记录存 `<data-dir>/system.db`。
两种任务：`function` 定时调用 APP 的 `base.schedule(name, handler)`
处理函数（与自定义路由同一 QuickJS 沙箱、同一权限复检）；
`crawl` 用无头层（`crates/jm-headless` 的 HTTP 引擎：抓取 +
提取标题/文本/链接/表格，**不跑 JS**）抓 URL 并写入指定
collection。调度支持标准 5 段 cron 与 `interval_secs` 间隔秒数。
cron 按任务 `schedule.timezone`（IANA 名，如 `Asia/Shanghai`）
墙钟求值；不填默认 daemon 系统时区（`JM_TIMEZONE` 环境变量
优先），创建时落库为显式值，时区功能上线前的老任务保持 UTC。
夏令时：不存在的墙钟时刻（春跳）当天跳过，重复的墙钟时刻
（秋叠）只在第一次触发。失败可重试：`max_retries`（0-10）次
额外尝试，`retry_backoff_secs`（默认 30）起指数退避翻倍、
上限 3600s，每次尝试一条带 `attempt` 的运行记录。单次执行
`timeout_secs` 上限（默认 300）：超时记 failed 并释放名额，
底层工作不强杀（函数受 QuickJS deadline、crawl 受 HTTP
超时约束），重试可能与僵尸尝试短暂重叠。全局并发上限
`JM_MAX_CONCURRENT_JOBS`（默认 4）：超限的到期任务顺延到
下一 tick，手动运行超限返回 429。**错过运行直接跳过、不补跑**：
daemon 停机或单次运行超时跨过触发点时，下次运行从当前时间
重新计算，不会出现补跑风暴；崩溃时遗留的 running 记录重启后
标记 failed。Console「任务」页可创建/编辑/启停/删除/手动
触发、预览下次运行、看运行历史详情（manifest 任务仅可启停）。

声明方式二选一（可混用）：

```jsonc
// apps/<id>/manifest.json（需 `tasks` 权限；daemon 幂等同步，
// 改声明即增删改任务，撤掉 tasks 权限即删除同步任务）
"schedules": [
  { "name": "stats-snapshot", "kind": "function",
    "interval_secs": 3600, "params": { "function": "statsSnapshot" } }
]
```

```sh
# 或 REST API 创建（APP 令牌需 `tasks` 权限且只能管自己 project）
curl -X POST localhost:8787/api/projects/bitable/jobs \
  -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"name":"抓取示例","kind":"crawl","schedule":{"cron":"0 9 * * 1-5"},
       "params":{"url":"https://example.com/","collection":"crawl_results"}}'
curl localhost:8787/api/projects/bitable/jobs -H "Authorization: Bearer $TOKEN"
curl -X POST localhost:8787/api/projects/bitable/jobs/<id>/run -H "Authorization: Bearer $TOKEN"
curl localhost:8787/api/projects/bitable/jobs/<id>/runs -H "Authorization: Bearer $TOKEN"
```

前端走 SDK `base.tasks.create/update/preview/list/get/delete/run/runs`
（update 为部分更新；preview 不落库预览下次运行时间）。
`base.log` 输出进运行记录的 `log`，返回值进 `result` 摘要。

crawl 的 SSRF 防护：目标 host 必须在白名单内——APP 任务用
manifest `fetch_hosts`（任务级 `allowed_hosts` 只能收窄）；
主令牌在非 APP project 建的任务用任务声明的 `allowed_hosts`。
解析出的每个地址都检查，私网/环回/链路本地默认拒绝，显式
`allow_private: true` 且 host 已在白名单才放行本地目标；
重定向逐跳复检（最多 5 跳）。残留风险：DNS 检查与连接之间
的 rebinding TOCTOU（HTTP 客户端暂不支持按已验证 IP 连接）。

无头引擎选型：本刀先落 HTTP 引擎。Obscura（Rust 无头浏览器，
V8+CDP，Apache-2.0）形态对，但 git-only 依赖 + V8 源码构建
成本高、项目年轻，暂不链接；接入点是 `jm-headless` 的
`HeadlessEngine` trait（新增 `ObscuraEngine`，任务参数加
`"engine": "obscura"` 即可，daemon 任务引擎不变）。触发条件：
出现必须跑 JS 才能抓的目标站，或定时 Agent 浏览成为产品面。


## 架构

```
┌────────────────────────────────────────────────────────┐
│ Rust 宿主进程 (base-shell)                              │
│  窗口 / 布局 / 标签状态 / 消息桥 / base:// scheme       │
│ ┌────────────────────────────────────────────────────┐ │
│ │ chrome BrowserView   base://shell                  │ │
│ │   标签栏 + 地址栏（Web UI）                          │ │
│ ├──────────────────────────────────┬─────────────────┤ │
│ │ content Panel                    │ sidebar         │ │
│ │   每标签一个 BrowserView          │  BrowserView    │ │
│ │   仅活动标签可见                  │  base://sidebar │ │
│ │   base://launcher / 网页 / APP   │  Agent 占位      │ │
│ └──────────────────────────────────┴─────────────────┘ │
└────────────────────────────────────────────────────────┘
        CEF 子进程: renderer / GPU / utility (helper)
```

- 外壳 UI 页面在 `crates/jm-shell/ui/`，编译时嵌入二进制，经自定义 `base://` scheme 托管
  （`base://shell`、`base://launcher`、`base://sidebar`、`base://app/<id>`）。
- 每个标签是独立的 CEF BrowserView（Alloy style），弹窗转为新标签。
- 快捷键：Ctrl/Cmd+T 新标签、Ctrl/Cmd+W 关标签、Ctrl/Cmd+L 聚焦地址栏、
  Ctrl/Cmd+D 收藏、Ctrl/Cmd+H 历史、Ctrl/Cmd+F 页内查找（计数/上下跳转/Esc 关闭）、
  Ctrl/Cmd+J 下载管理（直落 ~/Downloads，进度/取消/打开/所在目录）、
  Ctrl/Cmd +/-/0 缩放（地址栏百分比指示，按站点记忆）。

## 消息桥协议 v1（JS ↔ Rust）

命令类型定义在 `jm-contracts::BridgeCommand`，daemon / Agent 复用同一协议形态：**命令上行、状态快照下行**。

JS → Rust：`base://` 页面以 console 通道发送 JSON 命令，
Rust 在 DisplayHandler 中接收：

```js
console.log("__BASE_CMD__" + JSON.stringify({ type: 'navigate', input: 'example.com' }));
```

（S0 实测 CEF MessageRouter 的进程消息在 Alloy BrowserView 形态下未送达
Client，故先用 console 通道作传输层；上面的 JSON 命令协议不变，
后续可换回 MessageRouter 或 daemon 的 WS 通道。）

命令：`ready`、`navigate {input}`、`back`、`forward`、`reload`、
`new_tab {url?}`、`close_tab {id}`、`activate_tab {id}`、
`toggle_sidebar`、`open_app {app}`、`agent_tool {call}`、
`agent_instruction {text}`。

安全边界：桥按视图角色与标签当前 URL 鉴权，只接受 chrome / sidebar
视图与 `base://` 标签页的命令；外部网页发出的同名 console 消息会被忽略。

Rust → JS：状态变更时向 chrome 视图推送完整快照：

```js
window.__baseShellOnState({
  tabs: [{ id, title, url, loading, can_go_back, can_go_forward }],
  active_id, sidebar_visible
});
```

## Agent 侧边栏

侧边栏是可信 `base://` 页，工具调用经桥到 Rust 宿主，宿主用进程内
CDP（`execute_dev_tools_method` + observer，不开监听端口）操作当前
活动标签：提取文本/链接/表格（结构化行）、页面截图、高亮并点击
元素（文本或选择器）、填写输入框。工具定义在
`jm-contracts::AgentToolCall`，确定性指令解析（「提取表格」
「点击 登录」「填写 #name 张三」）与后续 LLM/MCP 共用同一形状。

「存入多维表格」由宿主执行：宿主读本地 data-dir 的主令牌（远程
daemon 用 `JM_MASTER_TOKEN`），把提取行建成 bitable base 文档，
写入**数据分叉**待 Console「分叉审查」合并（主数据合并前不变，
合并后可 undo）。令牌不进入任何页面。

侧边栏是对话式 UI：消息流保留历史、工具结果内嵌卡片、当前页
上下文卡片、快捷指令 chips。指令可规划为**多步计划**
（`{"steps":[...]}`，上限 8 步，整链严格校验、一步不合法全拒）：
确定性说法（「提取表格并存入多维表格」）不调模型，其余经 AI
网关规划。含写操作的计划只确认一次（逐步列明、写步标注），
随后按顺序执行并推送逐步进度，失败停在该步可从该步重试；
`save_to_bitable {from_previous:true}` 消费宿主保留的上一步
提取上下文，页面数据不经模型回抄。AI 规划经网关真流式
（`/api/ai/chat/stream`）增量渲染，模型 delta 到达即显示，
完成后以规划 summary 替换原始 JSON。

### AI 实时创建 APP

侧边栏说「帮我做一个 CRM」（或用「AI 创建 APP」输入框），AI 经
daemon 网关生成 APP 包：manifest + 单文件静态前端，数据走注入
令牌的 collections API。流程是**预览 → 确认 → 保存**：草稿先在
新标签沙箱预览（限制性 CSP、令牌只限自己 project，预览录入的
数据就是正式数据），点「保存到启动器」才落盘到用户 APP 区
`<data-dir>/apps/<id>/`（与内置 `apps/` 区分，注册表同时扫描，
启动器卡片带「AI 生成」徽标）；未确认不保存，可放弃草稿。
打开已保存的 AI APP 说「改一下，加上搜索」，生成修订版预览，
确认保存时旧版自动备份到 `<data-dir>/app-backups/`，侧边栏可
一键回滚上一版；数据在项目库里，改版/回滚都不动数据。

安全边界：生成/安装/回滚接口只认主令牌（外壳驱动，页面调
不了）；AI 应用只能声明前端权限（`data.kv`/`data.collections`/
`files`/`ai.chat`，永不能声明 `functions`/`tasks`）；生成代码
静态检查拒绝外链资源、eval、localStorage 等，安装时复检；
AI 应用以限制性 CSP 托管（`connect-src 'self'`），并开在自己
的 origin 上，读不到其他 APP 的令牌。侧边栏确认保存即记为
权限批准（见下）。

### 安装 / 权限审批 / 卸载（用户 APP）

启动器顶部「安装 APP」输入本地目录或 `.zip` 包路径即可导入
（包内需 `manifest.json` + `dist/index.html` 或根目录
`index.html`；zip 支持根目录或唯一顶层文件夹两种形状，解压有
zip-slip/大小/文件数防护）。导入落到用户 APP 区
`<data-dir>/apps/<id>/`，但**默认未批准**：启动器卡片带
「待批准权限」，点开弹窗列出 manifest 声明的权限（及
`fetch_hosts`），批准后才启用。审批状态存 daemon 系统库
`<data-dir>/system.db` 的 `app_approvals` 表；令牌按已批准
权限集派生，数据/AI/函数/任务每次复检都以已批准集为准。
改版（重装新包）新增权限时旧批准保留、新权限保持拒绝（403）
并显示「有新权限待批准」，重新批准后令牌轮换、新权限生效。
内置 APP 随底座发布、默认已批准，不可卸载，也不能被导入包
同 id 顶替。用户/AI APP 卡片可卸载：保留数据（只删包与批准
记录，重装后数据还在、需重新批准）或删除数据（项目库+文件+
任务一并删）。接口（主令牌专属）：`POST /api/apps/import`
`{path}`、`POST /api/apps/{id}/approve`、`POST
/api/apps/{id}/uninstall` `{delete_data}`；注册表
`GET /api/apps` 每项带 `entry_url`（独立 origin）、
`approved_permissions`/`pending_permissions`/`approval_state`。

### APP 商店（base://store）

启动器「APP 商店」或地址栏 `base://store`：精选目录随 daemon
二进制提供（`crates/jm-daemon/store/catalog.json` + 单文件模板，
离线可用；当前客户 CRM / 记账本 / 习惯打卡），一键安装后走
同一条权限审批链，卡片显示已安装版本与可更新提示（目录版本
高于已装版本时）。也可从外部安装：https `.zip` URL，或 GitHub
仓库（`owner/repo`、`owner/repo@分支` 或仓库 URL，拉 codeload
zipball，仓库根需 `manifest.json`）。下载只认 https、拒带凭证
URL、SSRF 校验每个解析地址、重定向逐跳复检、64MB 上限流式
读取，zip 复用 zip-slip/大小/文件数防护；来源标注在 manifest
的 `source`（store/url/github）与 `origin`（目录 id / 下载 URL /
owner/repo@ref），由 daemon 按实际渠道盖章，包自称无效。
接口（主令牌专属）：`GET /api/store/catalog`、
`POST /api/store/install` `{kind: catalog|url|github, id|url|repo}`。
开发逃生口（默认关）：`JM_STORE_ALLOW_INSECURE=1` 允许 http 与
私网下载目标，`JM_STORE_GITHUB_BASE` 覆盖 codeload 基址。

### MCP（外部 AI 接入）

让 Claude Code、Cursor 等外部 AI 连接底座：看已装 APP、提交它
写好的 APP、读数据、提议写数据/建任务。`jm-mcp` 是 stdio
MCP server（客户端拉起），它读本机数据目录的主令牌并转发到
daemon 的主令牌接口 `/api/mcp/*`——外部 AI 永远接触不到令牌；
开关、静态校验、待批准队列与审计日志都在 daemon 侧。

1. 打开 jmspace **设置 → MCP 区**，打开开关（默认关闭；关时
   所有工具调用被拒绝）。
2. 把设置页给出的配置 JSON 加进客户端（Claude Code 的
   `.mcp.json` 或 Cursor 的 `.muse/mcp.json`，形状相同）：

```json
{
  "mcpServers": {
    "jmspace": { "command": "/path/to/jm-mcp", "args": [] }
  }
}
```

3. 让 AI 参考仓库 `skills/jmspace/SKILL.md`（APP 规范、权限
   白名单、数据 API、示例模板 `examples/crm.html`）写 APP，
   它用 `submit_app` 提交。

工具：`list_apps` / `app_status` / `read_data` / `list_tasks`
只读直行；`submit_app` / `write_data` / `create_task` 只进
**待批准队列**，在设置 MCP 区查看权限/内容后批准才生效
（拒绝则丢弃）。提交的 APP 过与 AI 生成 APP 相同的校验
（权限只能 `data.kv`/`data.collections`/`files`/`ai.chat`，
单文件 HTML 禁外链/eval/localStorage），来源记为 `mcp`，
同 id 改版走备份/回滚链。每次调用记审计日志（工具/参数摘要/
结果，设置页可看最近记录）。没有 `playground_eval`：MCP 不在
daemon 里跑任意 JS，交互式验证用外壳 Playground。
`jm-mcp` 参数：`--data-dir` / `JM_DATA_DIR`（主令牌位置）、
`--daemon-url` / `JM_DAEMON_URL`（默认 `http://127.0.0.1:8787`）；
daemon 未运行或开关未开时工具返回明确指引。

## CDP（Agent 操作入口）

```sh
./base-shell --remote-debugging-port=9222 --url=https://example.com
python3 scripts/cdp_probe.py 9222   # 列出 targets 并提取页面标题/标题文本
```

## 本地运行

前置：Rust stable。CEF 二进制由 cef-rs 的 `export-cef-dir` 下载
（约 260MB 压缩包，解压后约 1.6GB，只需一次）：

```sh
git clone --depth 1 https://github.com/tauri-apps/cef-rs.git /tmp/cef-rs
cargo run --manifest-path /tmp/cef-rs/Cargo.toml -p export-cef-dir -- \
  --force "$HOME/.local/share/cef"
```

### macOS（Apple Silicon / Intel）

```sh
export CEF_PATH="$HOME/.local/share/cef"
export DYLD_FALLBACK_LIBRARY_PATH="$CEF_PATH:$CEF_PATH/Chromium Embedded Framework.framework/Libraries"
cargo build -p jm-shell
cargo run --manifest-path /tmp/cef-rs/Cargo.toml --bin bundle-cef-app -- \
  base-shell -o target/bundle
open target/bundle/base-shell.app
```

### Windows x64（PowerShell）

```pwsh
$env:CEF_PATH = "$env:USERPROFILE/.local/share/cef"
$env:PATH = "$env:PATH;$env:CEF_PATH"
cargo build -p jm-shell
cargo run --manifest-path C:\tmp\cef-rs\Cargo.toml --bin bundle-cef-app -- `
  base-shell -o target/bundle
.\target\bundle\base-shell.exe
```

注：Windows sandbox 模式必须经 bundle 产出的 bootstrap 可执行文件启动，
直接 `cargo run` 会报错，这是 CEF 的要求。

### Linux x64（开发验证）

```sh
export CEF_PATH="$HOME/.local/share/cef"
export LD_LIBRARY_PATH="$CEF_PATH"
cargo build -p jm-shell
cargo run --manifest-path /tmp/cef-rs/Cargo.toml --bin bundle-cef-app -- \
  base-shell -o target/bundle
./target/bundle/base-shell
# 无显示器时: xvfb-run -a ./target/bundle/base-shell
```

## 验证状态

见 `docs/verification.md`（已验证 / 未验证清单与截图）。
CI（`.github/workflows/ci.yml`）在 macOS ARM64 / Windows x64 / Linux x64
上构建并打包，产物为 artifact。

## 许可

MIT OR Apache-2.0。`crates/jm-shell/src/mac.rs` 适配自 cef-rs 的 cefsimple 示例
（MIT OR Apache-2.0）；CEF/Chromium 本体遵循其各自许可。
