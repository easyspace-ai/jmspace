# S0+S1 验证记录（2026-12-31，Linux VM + Xvfb）

## 已验证（实际运行 + 截图 + CDP 断言）

- `cargo build` 通过，零警告；`cargo test` 1/1（地址栏输入解析）。
- CEF 158.0.7（cef crate 158.1.1）经 export-cef-dir 下载，
  bundle-cef-app 打包后在 Xvfb 下真实启动，窗口 1280x800。
- 双视图布局：chrome 1280x88、内容区 1280x712、侧边栏展开 340x712
  （CDP 读 innerWidth/innerHeight 断言）。
- 启动器页渲染（笔记/多维表格/待办卡片）：`screenshots/01-launcher.png`
- 地址栏导航到 example.com（到达站点；VM 网络 SSL 拦截导致
  Privacy error 页，属环境问题）：`screenshots/02-example-tab.png`
- 新建第二标签、标签标题跟随页面 title：`screenshots/03-two-tabs.png`
- 启动器卡片打开 APP 占位页 `base://app/notes`：
  `screenshots/04-app-placeholder.png`
- Agent 侧边栏开关：`screenshots/05-sidebar.png`
- 后退回启动器：`screenshots/06-back.png`
- 点击标签切换、点击关闭按钮关标签：`screenshots/07-after-close.png`
- CDP：`--remote-debugging-port=9222` 后 `scripts/cdp_probe.py`
  列出全部 page targets 并 Runtime.evaluate 提取标题/H1 成功。
- 交互驱动脚本：`scripts/verify_ui.py`（经桥命令驱动全流程，断言通过）。

## 踩坑记录

- CEF BoxLayout 必须给子视图非零 preferred_size 且
  cross_axis_alignment=STRETCH，否则内容区尺寸为 0。
- 持 shell 锁调用 add_child_view 会死锁（CEF 同步回调抢同一把锁）；
  所有 CEF 调用必须在锁外。
- CEF MessageRouter 进程消息在 Alloy BrowserView 形态下未送达 Client
  （根因未查明），桥传输层改用 console 通道 + 角色/URL 鉴权。
- root 运行需 `--no-sandbox`（已支持该开关透传）。

## 未验证（需实机 / CI）

- macOS 实机：窗口行为、中文输入法、签名/公证、helper bundle。
- Windows 实机：sandbox bootstrap 启动、窗口行为、中文输入法。
- 窗口 resize 跟随：布局为 CEF BoxLayout + bounds_changed 钩子，
  本机无 xdotool、CDP Browser.setWindowBounds 对 Alloy 窗口不可用，
  未实际拖拽验证。
- 真实网站完整加载（VM SSL 拦截）、视频/H.264、Chrome 扩展加载。
- 快捷键 Ctrl/Cmd+T/W/L 已实现，未实际按键验证。

## 用户实机检查清单（Mac）

1. 按 README macOS 步骤构建并 `open target/bundle/base-shell.app`。
2. 启动器卡片点击、地址栏输入中文搜索词与网址、中文输入法组词。
3. 新建/切换/关闭标签，侧边栏开关，拖拽窗口 resize。
4. 打开真实网站（如 bilibili / 知乎）看加载与滚动。
5. Cmd+Q 退出是否干净、Dock 图标点击是否恢复窗口。

## Workspace 重构验证（2026-12-31）

- 结构：jmspace monorepo，crates/jm-contracts、jm-daemon、jm-shell、
  jm-headless + packages/sdk + apps/{notes,bitable,todo} 占位。
- `cargo build --workspace` 零警告；`cargo test --workspace` 4 passed。
- jm-daemon 独立启动（无 shell）：/health、KV PUT/GET/LIST/DELETE、
  按项目分 SQLite 文件隔离、非法 project id 400、删后 404 均 curl 验证；
  @jmspace/sdk 用 node 实测 health/kv 通过。
- jm-shell 迁移后 xvfb 真实启动：CDP 见 base://launcher、base://shell、
  base://sidebar 三视图，启动器截图 docs/screenshots/08-workspace-launcher.png。
- 未验证：Mac 打包新路径（bundle metadata/ui/mac/OsEventArg 已保留适配，
  需 Mac 实机）、Windows 构建、CI 实际运行。

## 底座一体化验证（2026-12-31）

- 外壳守护：不预起 daemon 直接启动 shell（xvfb+CDP），daemon 被
  自动拉起（进程参数 --addr/--apps-dir/--data-dir 可见），启动器
  显示「daemon 已由外壳拉起」与注册表卡片（多维表格已构建、
  笔记/待办「未构建」徽标），截图 11-launcher-registry.png；
  点击多维表格卡片打开 APP 并「已同步」，截图 12-bitable-authed.png。
- 外壳经 CDP Browser.close 干净退出后，其拉起的 daemon 被终止
  （8787 关闭）；外部预先启动的 daemon 在外壳退出后仍运行。
- 鉴权 curl 矩阵：无令牌 401、错令牌 401、APP 令牌访问自己
  project collections 200、访问别的 project 403、用未声明权限
  （bitable 令牌调 kv）403、files 上传 201、主令牌 200、
  伪造 Host 头 403（health 与数据 API 均拒）、文件无令牌 401 /
  ?token= 200、数据 API 无 CORS 头。master-token 文件 0600。
- --no-auth 显式关闭后无令牌访问 200，启动日志标注 OFF。
- 未验证：Mac bundle 内 daemon 二进制位置（外壳按同目录、
  ../Resources、../Helpers、target/{debug,release}、PATH 顺序
  查找，Mac 打包时需把 jm-daemon 放进 .app 并实机确认）、
  Windows 守护进程终止行为、远程 JM_DAEMON_URL 实机。

## Agent 侧边栏验证（2026-12-31，第二刀）

- 通道：进程内 CDP（CEF execute_dev_tools_method + DevTools
  observer，Runtime.evaluate / Page.captureScreenshot），不开
  远程调试端口；工具定义 jm-contracts::AgentToolCall。
- `cargo build --workspace` 零警告；`cargo test --workspace`
  12 passed（含指令解析、bitable 文档构建单测）。
- xvfb 真外壳 + 本地测试页（scripts/agent_test_page.html，
  scripts/verify_agent.py 驱动真侧边栏 UI）全断言通过：
  侧边栏上下文跟随标签；提取表格得结构化行（名称/价格/产地，
  苹果/香蕉/橙子）；存入多维表格后 daemon API 回读确认
  base-agent-* 文档、字段与 3 条记录正确；填写 #name=张三 +
  点击「登录」后页面状态变为「已登录：张三」（截图见蓝色
  高亮框）；截图工具图片在侧边栏渲染；指令「提取链接」解析
  执行、未知指令返回支持清单。
- 安全：测试页加载时自发 __BASE_CMD__ toggle_sidebar 与
  agent screenshot 均被桥鉴权忽略（侧边栏未被页面开关、
  无截图结果）；主令牌只在宿主进程内使用。
- 截图：13-agent-extract-table.png、14-agent-sidebar.png。
- 未验证：Mac/Windows 实机侧边栏手感、真实复杂站点
  （iframe/Shadow DOM 内元素不在本刀范围）、LLM 指令理解
  （第三刀 AI 网关）。

## AI 网关验证（2026-12-31，第三刀，mock 模型）

- VM 无真实模型密钥，用 `scripts/mock_llm.py`（OpenAI 兼容 mock，
  按提示词返回建表 JSON/公式/工具调用，含一个非法工具）验证全链路；
  真实模型（Ollama/云）未验，用户 Mac 配 `ai.json` 后验。
- 网关：`GET /api/ai/status`、`POST /api/ai/chat`（非流式）；
  配置 `<data-dir>/ai.json`（0600，首次启动生成 ai.example.json）
  或 `JM_AI_BASE_URL/JM_AI_MODEL/JM_AI_API_KEY` 环境变量（优先，
  改文件即生效）；模型由 daemon 配置决定，密钥只发往上游、
  不进 status、不进页面（E2E 断言页面 HTML 无 key）。
- 鉴权矩阵 curl 实测：无令牌 401；notes APP 令牌（未声明
  `ai.chat`）status/chat 均 403；bitable 令牌（manifest 已加
  `ai.chat`）200；mock 侧确认收到配置的 model 与
  `Authorization: Bearer <key>`；非法 role 400；未配置 daemon
  status configured=false、chat 503 并说明配法。
- bitable AI 接回：生成/建表/公式/提取/查询/清洗/简报在适配层
  组装提示词走网关；headless Chromium 真 UI 点「AI 智能建表」→
  输入「个人读书管理表」→ 预览渲染 mock 返回的 5 字段/2 记录
  （截图 15-bitable-ai-create.png）；公式提示词经网关返回
  `{单价}*{数量}`。SDK `ai.chat/ai.status` node 实测通过。
- 侧边栏 LLM 指令（xvfb 真外壳）：「帮我把页面里的价格表抓下来」
  经 mock 产出 extract_table 并真实提取（截图 16）；写工具
  「帮我点一下登录按钮」先显示「将执行 点击「登录」」确认框、
  页面未动（截图 17），确认后才点击；确定性写指令同样确认、
  取消有效；模型产出非法工具 `run_shell` 被严格校验拒绝未执行；
  「帮我订机票」明确拒绝并给支持清单。
- `cargo build --workspace` 零警告；`cargo test --workspace`
  15 passed；bitable `bun run build` + `tsc --noEmit` 干净。
- 未验证：真实模型效果与延迟、流式输出（本刀非流式）、
  Mac/Windows 实机、AI 调用配额/计费统计、多步工具链
  （如提取后自动存入仍需手动点保存）。
