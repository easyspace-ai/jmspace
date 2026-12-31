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
文档 / files / 静态 APP 托管）+ 第一个真 APP「多维表格」**
（原 ketable 前端，见 `apps/bitable/`）。后续切片：S2 Agent 经
CDP 操作标签页、APP 安装与权限、S4 无头任务引擎、AI 网关。

## jm-daemon（独立部署验证）

```sh
cargo run -p jm-daemon -- --addr 127.0.0.1:8787 --data-dir ./jm-data --apps-dir apps
# 或环境变量 JM_DAEMON_ADDR / JM_DATA_DIR / JM_APPS_DIR
# 多维表格 APP（先在 apps/bitable 里 bun install && bun run build）:
#   http://127.0.0.1:8787/apps/bitable/
curl http://127.0.0.1:8787/health
curl -X PUT http://127.0.0.1:8787/api/projects/crm/kv/settings \
  -H 'content-type: application/json' -d '{"value":{"theme":"dark"}}'
curl http://127.0.0.1:8787/api/projects/crm/kv/settings
```

每项目一个 SQLite 文件（`<data-dir>/projects/<project>.db`），
物理隔离。APP 侧用 `packages/sdk` 的 `createClient({project})`。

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
`toggle_sidebar`、`open_app {app}`。

安全边界：桥按视图角色与标签当前 URL 鉴权，只接受 chrome / sidebar
视图与 `base://` 标签页的命令；外部网页发出的同名 console 消息会被忽略。

Rust → JS：状态变更时向 chrome 视图推送完整快照：

```js
window.__baseShellOnState({
  tabs: [{ id, title, url, loading, can_go_back, can_go_forward }],
  active_id, sidebar_visible
});
```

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
