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

## 第五刀：任务引擎 + 无头执行层验证（2026-12-31）

- 任务模型：jobs/runs 存 `<data-dir>/system.db`；API
  `POST/GET/DELETE /api/projects/{p}/jobs`、`GET .../jobs/{id}`、
  `POST .../jobs/{id}/run`、`GET .../jobs/{id}/runs`，新权限
  `tasks`（data_auth 复检：无权限 403、跨 project 403、无令牌
  401 均 curl 实测）。SDK `base.tasks.*` node 实测通过。
- 调度：5 段 cron（UTC，含 `*/n`、范围、列表、dom/dow OR 规则、
  周日 0/7、闰年 2-29，单元测试覆盖）+ `interval_secs`。
  错过运行跳过不补跑；interval=2s 任务自动跑 ≥2 次、daemon
  停机 3s 后重启恢复且无补跑风暴（runs 增量断言）均实测。
- function 任务：manifest `schedules` 声明 + `base.schedule`
  注册（bitable `stats-snapshot` 每小时快照统计到 KV
  `stats:latest`）；manifest 同步幂等（启动即同步、5s 周期
  同步，撤声明/撤 `tasks` 权限删任务）；手动 run 成功、
  `base.log` 进 run log、返回值进 result、KV 回读 records=2。
- crawl 任务：jm-headless HTTP 引擎（不跑 JS）抓本地测试页，
  标题/链接/表格提取入库 collection 并回读（rows 含表头 3 行）；
  SSRF：私网未显式 `allow_private` 拒绝、host 不在白名单拒绝，
  均实测 failed + 明确 error。重定向逐跳复检（代码路径，
  未单独实测重定向链）。
- Obscura 本刀未接：git-only 依赖 + V8 源码构建成本、项目年轻；
  接入点为 `HeadlessEngine` trait 新增 `ObscuraEngine`
  （任务参数 `"engine": "obscura"`），触发条件见 README
  任务引擎节与 jm-headless crate 文档。
- `cargo build --workspace` 零警告；`cargo test --workspace`
  24 passed（contracts 5 + daemon 11 + headless 4 + shell 4）。
- 未验证：JS 渲染页抓取（HTTP 引擎已知限制）、cron 本地时区
  （当前 UTC）、任务 UI（本刀只有 API+日志）、Mac/Windows 实机、
  DNS rebinding TOCTOU（残留风险已写明）。

## 笔记与待办真 APP（2026-12-31）

- 零构建静态 APP：manifest 新增 `"static": true`（contracts
  `AppManifest.static_app`），daemon 对 static APP 直接托管
  `apps/<id>/` 目录（无 dist），注册表 `built` 同规则判定；
  `manifest.json` 与 `functions/` 永不对外托管。notes/todo
  均为单文件 `index.html` 原生 JS，权限仅 `data.collections`，
  令牌经 `window.__JM_APP__` 注入，数据走 collections 文档。
- notes：列表/新建/删除/搜索/置顶、Markdown 编辑+预览、
  600ms 防抖自动保存；todo：增删改、勾选、优先级、截止日期、
  状态筛选、统计与清除已完成。
- 验证：daemon 独立启动，注册表三 APP 均 `built:true`；
  headless Chromium CDP 真操作 13 项断言全过（新建笔记自动
  保存、预览渲染、置顶、搜索、刷新持久化；待办添加/排序/
  统计/勾选/逾期筛选/编辑/刷新持久化）。截图
  `docs/screenshots/18-notes-app.png`、`19-todo-app.png` 已读图。
- `cargo test --workspace` 25 passed（新增 static manifest 解析）。
- 未验证：Mac/Windows 实机手感、中文输入法。

## AI 实时创建 APP（2026-12-31，mock 模型）

- daemon 新增 `appgen.rs`：主令牌专属 generate/install/discard/
  rollback 接口；草稿存 `<data-dir>/app-drafts/` 不进注册表，
  预览 `/apps-preview/<draft>/` 带限制性 CSP + 本 project 能力
  令牌（预览录入即正式数据）；确认后安装到用户 APP 区
  `<data-dir>/apps/`，注册表合并扫描内置+用户（内置同 id 优先，
  安装拒绝冲突）；改版先备份旧版到 `<data-dir>/app-backups/`，
  回滚为版本互换，数据在项目库不受影响。
- 安全校验：app id 格式、权限白名单（AI 应用只能声明
  data.kv/data.collections/files/ai.chat）、HTML 静态检查（外链
  资源/http(s) 地址/eval/Function/document.write/localStorage/
  cookie/XHR/WebSocket/sendBeacon/import/CSS url() 全拒，必须用
  `__JM_APP__` + collections API），安装时复检草稿。
- 侧边栏：指令「帮我做一个 CRM」确定性识别创建意图，打开 AI
  APP 时「改一下…」识别修订意图；另有「AI 创建 APP」输入框与
  草稿保存/放弃、回滚按钮。启动器 AI 卡片带徽标。
- 验证（xvfb 真外壳 + `scripts/mock_llm.py` CRM 生成器 +
  `scripts/verify_appgen.py` 全断言通过）：无令牌 generate 401、
  APP 令牌 403；草稿预览录入客户张三、确认前注册表无 crm；
  保存后注册表 source=ai、启动器卡片、预览数据带入正式 APP；
  kill 并重启 daemon 后 APP 与客户数据仍在；notes 令牌跨
  project 读 crm 数据 403；「改一下，加上搜索和备注」生成
  v0.1.1（搜索+备注列）保存后张三保留；回滚 v0.1.0 数据保留。
  截图 `20-ai-app-preview.png`、`21-ai-app-installed.png`、
  `22-ai-app-revised.png` 已读图。
- 未验证：真实模型生成质量（mock 只证明链路与校验；Mac 配
  ai.json 后验）、Mac/Windows 实机。残留风险：APP 同源令牌
  互读——下一刀已修（见下）。

## APP 安装/权限审批 + 每 APP 独立 origin（2026-12-31，Linux VM + Xvfb）

- origin 方案实测：系统 DNS 把 `*.localhost` 解析成代理 fake-IP，
  但 CEF/Chromium 自行把 `*.localhost` 解析到 loopback（真外壳
  打开 `http://bitable.localhost:8788/` 成功），故采用
  `<app_id>.localhost:<port>`，不需要每 APP 独立端口/自定义
  scheme。daemon 按 Host 路由：APP origin 下非 API 路径服务该
  APP（根路径=index，兼容旧 `/apps/<id>/` 资源前缀），API/健康
  检查照常；apex `/apps/<id>/` 与 `/apps-preview/<draft>/` 只
  302 跳转到各自 origin，不再在共享源注入令牌。注册表
  `entry_url`、草稿 `preview_url` 均为独立 origin 绝对 URL；
  启动器/侧边栏打开 APP 用新 origin；「改一下」修订意图按
  origin host 的 app 标签识别。bitable vite base 改相对路径
  并重建（tsc 干净）。
- 审批模型：`app_approvals` 表进 system.db。内置 APP 默认
  已批准；用户/AI APP 令牌按已批准权限集派生，数据/AI/函数/
  任务复检全走有效（已批准∩声明）权限集。AI 草稿确认保存记
  批准；导入（目录/zip，zip-slip/64MB/2000 文件防护，manifest
  权限白名单校验、拒内置同 id）默认未批准，启动器弹窗列权限
  批准；改版新增权限未批准前 403、批准后令牌轮换 200；卸载
  保留/删除数据二选一，保留时重装数据还在、需重新批准；内置
  不可卸载。接口主令牌专属（无令牌 401）。
- 验证（xvfb 真外壳 + `scripts/verify_install_origin.py` 全断言
  通过）：注册表三内置 APP entry_url 为各自 origin 且已批准；
  apex 302 到 `notes.localhost`；笔记与多维表格
  `location.origin` 不同，笔记页 fetch 多维表格 origin 读令牌
  被同源策略挡（BLOCKED）；启动器导入测试 APP zip → 待批准
  卡片 → 审批弹窗列权限（截图 `23-app-approval.png` 已读图）
  → 批准 → 打开在 `testapp.localhost` origin 写/读数据成功、
  未声明 kv 403（截图 `24-testapp-origin.png` 已读图）；v2
  新增 `data.kv` → partial、kv 仍 403 → 重新批准 → kv 200；
  卸载保留数据 → 重装批准 → 数据还在。目录导入、无令牌导入
  401、内置卸载 403、todo origin 标题另以 curl 验。
  `scripts/verify_appgen.py` 回归全过（草稿/正式 APP 均在独立
  origin，确认保存后 approval_state=approved）。
  `cargo build/test --workspace` 零警告全过（30 tests）。
- 未验证：Mac/Windows 实机上 `*.localhost` 解析与启动器手感
  （Chromium 行为一致性预期成立，但未实测）；服务器域名部署
  需通配 DNS（未实测）。旧版已装 AI APP 无批准记录，升级后
  会显示待批准，点一次批准即可（数据不受影响）。

## 打包与首次运行验证（2026-12-31，Linux VM + Xvfb）

- `scripts/package.sh` 实跑：release 构建 + bun 构建 bitable +
  组装 `dist-package/jmspace-0.1.0-linux-x86_64/`（shell/helper/
  jm-daemon + apps/{notes,bitable(dist+functions),todo} + CEF
  运行时，strip 后 378M，tar.gz 160M）。
- 解压 tar.gz 到干净目录、干净 HOME（env -i）启动 `./jmspace.sh`：
  daemon 自动拉起（apps-dir=包内 apps，data-dir=
  `$HOME/.local/share/jmspace` 自动创建，CEF 缓存同目录
  cef-cache），启动器三 APP 可开（各自 origin 渲染）。
- 笔记新建自动保存；启动器「设置」填 mock AI 配置保存 →
  ai.json 0600、显示已配置、密钥不出现在页面；侧边栏自然
  指令经网关提取测试页表格成功。截图
  `screenshots/25-launcher-settings.png` 已读图。
- 杀外壳（daemon 随之停止）同 HOME 重启：笔记与 AI 配置仍在。
  脚本：`scripts/verify_package.py` phase1/phase2 全过。
- `cargo build/test --workspace --release` 零警告、30 tests。
- 未验证：Mac .app/DMG 与 Windows zip 仅脚本就绪（CI 三平台
  打包出 artifact，workflow 需手动放置才生效），签名/公证/
  自动更新未做；Mac/Windows 实机首次运行手感未验。

## 设置页 + Playground 验证（2027-01-01，Linux VM + Xvfb + mock 模型）

- 设置页 `base://settings`（工具栏齿轮/启动器卡片/地址栏）：通用区
  daemon 健康与谁拉起的、数据/APP 目录正确；AI 表单保存 mock 配置
  → 已配置、密钥不回显；「测试连接」经网关最小请求成功显示模型回复；
  APP 管理列三内置 APP 与已批准权限；任务列表显示 bitable
  stats-snapshot（每 1 小时）。截图 `screenshots/26-settings.png` 已读图。
- Playground `base://playground`：内置示例逐个真跑全过——健康检查、
  KV 读写删（counter 自增 42）、collections 增删查、文件上传下载
  （中文内容回读一致）、AI 对话（mock 回复）、bitable `/fn/stats`
  （自动切 bitable project + 真实数据警告横幅）、间隔任务创建→
  runs succeeded→删除。切 notes project 读到种子笔记；未声明的
  data.kv 调用在控制台显示 403。片段保存后重启外壳仍在，AI 配置
  同样保留。截图 `screenshots/27-playground.png` 已读图。
  脚本：`scripts/verify_settings_playground.py` phase1/phase2 全过。
- 安全形态：Playground 调用经桥由宿主代理，能力令牌只在宿主进程
  （daemon 主令牌专属 `POST /api/playground/token` 解析，沙盒
  project 合成全套数据权限、真实 APP 只给已批准集），宿主限制路径
  只能是所选 project API / AI 网关 / health（单元测试覆盖跨
  project/admin 路径/token 参数拒绝）。
- `cargo build/test --workspace` 零警告、32 tests。
- 未验证：Mac/Windows 实机手感与 Cmd+Enter（代码同路径，未实测）；
  真实模型测试连接（mock 只证明链路）。

## MCP Server + Skill 验证（2027-01-01，Linux VM）

- 新 crate `crates/jm-mcp`：stdio MCP server（客户端拉起，读数据
  目录主令牌转发 daemon 主令牌接口 `/api/mcp/*`，外部 AI 不接触
  令牌）；开关/静态校验/待批准队列/审计日志都在 daemon
  （`crates/jm-daemon/src/mcp.rs`，system.db 三表）。工具
  list_apps/app_status/read_data/list_tasks 只读直行；
  submit_app/write_data/create_task 只进待批准队列，设置页 MCP
  区批准才生效。无 playground_eval（不在 daemon 跑任意 JS）。
- `scripts/verify_mcp.py` 真连 stdio JSON-RPC 全过：默认关拒绝
  →开启 list_apps→外链脚本/functions 权限提交被拒→CRM 提交
  pending 且不在注册表→write_data pending 时数据不变→
  create_task pending→批准后数据读回/任务 source=mcp→拒绝不
  落盘→批准 CRM 安装（source=mcp、限制性 CSP、令牌注入、录入
  客户后 MCP 读回）→改版加 data.kv 未批准前不授予、批准后
  v0.1.1 生效→审计含全部工具与批准/拒绝且参数摘要脱敏→关
  开关再拒绝。
- xvfb 真外壳：设置 MCP 区默认关、配置 JSON 显示 jm-mcp 路径；
  点开关开启→jm-mcp 提交 CRM→设置待批准队列显示权限与批准/
  拒绝按钮、审计记录→点批准→APP 列表出现「客户管理 · 外部
  AI (MCP)」→打开 crm.localhost 录入客户成功。截图
  `screenshots/28-mcp-settings.png`、`29-mcp-crm-app.png` 已读图。
- Skill：`skills/jmspace/SKILL.md` + `examples/crm.html` 模板
  （即验证提交的 CRM）。打包脚本三平台带 jm-mcp 二进制。
- `cargo build/test --workspace` 零警告、34 tests。
- 未验证：Claude Code/Cursor 真客户端连接（协议为标准 stdio
  JSON-RPC，脚本按同形态真连）；Mac/Windows 实机与打包内
  jm-mcp 路径（设置页按同目录/Resources/target 顺序解析）。
