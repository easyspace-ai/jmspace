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
    jm-headless/   # 无头执行层（Obscura 封装，当前为接口占位）
  packages/sdk/    # JS SDK，APP 开发者面对的契约
  apps/            # 内置 APP（notes / bitable / todo，占位）
  docs/ scripts/   # 验证记录与 CDP 脚本
```

依赖纪律：`jm-daemon` 只依赖 `jm-contracts`，绝不依赖
`jm-shell`；`jm-shell` 只经 HTTP/WS 协议连 Daemon，不链接其
内部代码；APP 只依赖 SDK 契约。三种部署形态：本地外壳+本地
Daemon、只跑 Daemon 二进制在服务器（普通浏览器访问 APP）、
本地外壳连远程 Daemon。

当前阶段：**S0+S1 基础浏览器 + Daemon 通用能力（KV / collections
文档 / files / 静态 APP 托管）+ 第一个真 APP「多维表格」+
底座一体化（外壳自动拉起/守护 Daemon、APP 注册表、能力令牌
鉴权与权限复检）+ Agent 侧边栏经 CDP 操作标签页 + AI 网关
（bitable AI 功能接回、侧边栏自然语言指令）+ JS 自定义
路由/函数（QuickJS 沙箱）**。后续切片：S4 无头任务引擎。

## 一体化运行（一条命令）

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
`JM_DATA_DIR`。daemon 找不到/启动失败时启动器页会显示明确状态。

## jm-daemon（独立部署）

```sh
cargo run -p jm-daemon -- --addr 127.0.0.1:8787 --data-dir ./jm-data --apps-dir apps
# 或环境变量 JM_DAEMON_ADDR / JM_DATA_DIR / JM_APPS_DIR
curl http://127.0.0.1:8787/health
curl http://127.0.0.1:8787/api/apps   # APP 注册表（manifest 扫描）
```

每项目一个 SQLite 文件（`<data-dir>/projects/<project>.db`），
物理隔离。APP 侧用 `packages/sdk` 的 `createClient({project})`。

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
  （`JM_ALLOWED_HOSTS`）的 Host 头，防 DNS rebinding；数据 API
  不开 CORS。服务器部署到域名下时需配 `--allowed-hosts`。
- **开发逃生口**：`--no-auth` 显式关闭鉴权（默认开，不要在
  部署环境使用）。

### AI 网关

模型配置只存在 daemon，密钥永不下发到页面。两种配法（环境变量优先，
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
- `POST /api/ai/chat`：`{messages, temperature?, max_tokens?}` →
  `{content, model}`，非流式；模型由 daemon 配置决定，调用方不能换。
  未配置返回 503 并说明配法，上游超时 504、上游错误 502。
- 权限：APP 令牌须在 manifest 声明 `ai.chat`，每次复检；主令牌全通。
  SDK：`base.ai.chat(messages)` / `base.ai.status()`。
- 侧边栏自然语言指令：已知句式本地解析不花模型调用；未知指令经
  网关产出工具调用 JSON，严格校验后执行，写操作（点击/填写/保存）
  先在侧边栏确认。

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
- 快捷键：Ctrl/Cmd+T 新标签、Ctrl/Cmd+W 关标签、Ctrl/Cmd+L 聚焦地址栏。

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

「存入多维表格」由宿主执行：侧边栏只传提取数据，宿主读本地
data-dir 的主令牌（远程 daemon 用 `JM_MASTER_TOKEN`），把提取行
建成 bitable base 文档写入 daemon collections。令牌不进入任何页面。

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
