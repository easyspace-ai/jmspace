# base-shell

本地应用底座的桌面外壳：纯 Rust 宿主 + CEF（Chromium）浏览器视图。
不用系统 WebView，不绑 Tauri 框架（只借 Tauri 团队维护的
[cef-rs](https://github.com/tauri-apps/cef-rs) 绑定）。

当前阶段：**S0+S1 基础浏览器**。后续切片：S2 Agent 经 CDP 操作标签页、
S3 base-daemon（APP 安装/数据 API）、S4 无头任务引擎。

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

- 外壳 UI 页面在 `ui/`，编译时嵌入二进制，经自定义 `base://` scheme 托管
  （`base://shell`、`base://launcher`、`base://sidebar`、`base://app/<id>`）。
- 每个标签是独立的 CEF BrowserView（Alloy style），弹窗转为新标签。
- 快捷键：Ctrl/Cmd+T 新标签、Ctrl/Cmd+W 关标签、Ctrl/Cmd+L 聚焦地址栏。

## 消息桥协议 v1（JS ↔ Rust）

后续 daemon / Agent 复用同一协议形态：**命令上行、状态快照下行**。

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
cargo build
cargo run --manifest-path /tmp/cef-rs/Cargo.toml --bin bundle-cef-app -- \
  base-shell -o target/bundle
open target/bundle/base-shell.app
```

### Windows x64（PowerShell）

```pwsh
$env:CEF_PATH = "$env:USERPROFILE/.local/share/cef"
$env:PATH = "$env:PATH;$env:CEF_PATH"
cargo build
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
cargo build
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

MIT OR Apache-2.0。`src/mac.rs` 适配自 cef-rs 的 cefsimple 示例
（MIT OR Apache-2.0）；CEF/Chromium 本体遵循其各自许可。
