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

## Daemon 独立 BaaS：Console + 服务器部署形态（2027-01-01）

- 功能对照：`docs/daemon-baas-roadmap.md` 按代码实查逐项对照
  Appwrite/Forkbase（已有/部分/缺失/不做），缺失排序：用户认证
  →备份 API→日志→Realtime(SSE)→API Keys→FTS/字段查询→
  Agent fork/merge/undo→Messaging→AI 流式/用量→任务重试/时区。
- Console：daemon 托管 `/console`（单文件前端嵌入二进制），
  主令牌登录换 HttpOnly+SameSite=Strict session cookie（system.db
  存哈希、7 天过期），写操作需 X-CSRF-Token，登录失败限速
  （同 IP 5 分钟 10 次）。模块：总览、数据浏览器（KV 增删改、
  collections 文档 JSON 编辑、文件下载/删除）、APP 批准/卸载、
  任务手动触发/运行日志、MCP 开关/待批准/审计、AI 配置+测试。
  外壳设置页加「打开 Console」入口（新标签页开 daemon /console），
  设置页保留为外壳内快捷配置。
- 独立部署：`--single-domain`/`JM_SINGLE_DOMAIN` 单域回退
  （/apps/<id>/ 同源托管，文档注明 token 同源风险）、
  `--public-url`/`JM_PUBLIC_URL` 入口链接生成；
  `docs/deploy-daemon.md`（通配 DNS vs 单域取舍、反向代理、
  备份）+ `deploy/jm-daemon.service` + `deploy/Dockerfile.daemon`。
- `scripts/verify_console_standalone.py` 全过：只起 daemon
  （单域模式、无外壳），curl 鉴权矩阵（未登录 401、错令牌 401、
  cookie HttpOnly、无 CSRF 写 403、KV 写/读、entry_url 单域形态）；
  普通 headless Chromium 打开 /apps/bitable/ 种子表渲染、经 APP
  注入令牌写记录、刷新后读回持久化；同浏览器登录 /console
  总览+数据浏览器渲染，Console 看到 APP 写入的文档并删除；
  退出后 session 失效。截图 `screenshots/30-console.png`、
  `31-bitable-standalone.png` 已读图。
- 回归：`cargo build/test --workspace` 零警告（36 tests）；
  `scripts/verify_mcp.py` 全过。
- 未验证：Docker 镜像未实际构建（本机无 docker）；systemd unit
  未在真实服务器跑；通配域名+TLS 形态未实测（本地子域名形态
  此前已验）；Mac/Windows 实机 Console 手感。

## 用户认证（2027-01-01，Linux VM + headless Chromium）

- 设计：每 project 独立用户库（project SQLite 内 users/
  user_sessions 表），邮箱+密码 argon2id（OWASP 参数 m=19MiB
  t=2 p=1，PHC 存储），admin/member 两角色、首个用户自动
  admin、最后一个 admin 不可降级/禁用；session 不透明令牌
  只存 SHA-256 哈希、7 天过期，登出/改密/禁用/重置密码即
  撤销；登录限速（同 project+邮箱+IP 5 分钟 10 次失败→429）、
  未知邮箱/错密码/已禁用统一错误且未知邮箱也跑一次 argon2
  验证防枚举/时序。`require_auth` 开关：manifest 声明或
  Console 按 project 覆盖（Console 优先），默认关；开启后
  数据/fn/AI 接口除 APP 能力令牌外须带用户 session
  （HttpOnly cookie `jm_user_<project>` 或 `X-JM-User-Session`
  头），未登录 401 `code=auth_required`，主令牌旁路（管理
  通道）。认证接口本身须带绑定该 project 的 APP/主令牌。
  函数内 `base.user` 为当前用户或 null（定时任务 null）。
- Console「用户」页：按 project 列用户（角色/活跃 session）、
  创建/提升降级/禁用启用/重置密码、require_auth 开关。
  SDK `base.auth.register/login/logout/me/changePassword/
  config`（session 内存持有+cookie 双通道）；Playground
  `base.auth` + 内置示例，桥透传 user_session。 多维表格
  api.ts 401 auth_required 时弹登录/注册门并重试原请求。
- `scripts/verify_user_auth.py` 全过（单域独立部署、无外壳）：
  弱密码/坏邮箱 400、无 APP 令牌注册 401、首用户 admin、
  重复注册模糊 409、登录错误统一、require_auth 关时仅 APP
  令牌可写、Console 开启后数据/fn/AI 未登录 401、session
  头/cookie 均通过、主令牌旁路、`base.user` 进函数、
  跨 project 同邮箱独立账号且 session 不互通、改密/禁用/
  重置/登出均撤销 session、最后 admin 409、限速 429；
  headless Chromium 打开多维表格见登录门、错密码内联报错、
  登录后数据加载、刷新保持登录，Console 用户页渲染。
  截图 `screenshots/32-bitable-login-gate.png`、
  `33-bitable-logged-in.png`、`34-console-users.png` 已读图。
  SDK 经 node 实测（require_auth 开：未登录写被拒→注册→
  读写→me→登出）。
- 回归：`cargo build/test --workspace` 零警告（39 tests）；
  `verify_console_standalone.py`、`verify_mcp.py` 全过；
  bitable `bun run build` 成功。
- 未验证/后续：OAuth、邮箱验证、邮件找回密码未做；数据按
  用户行级隔离（owner）未做（require_auth 只保证「有人
  登录」，不区分数据归属）；注册开放策略（邀请制/关闭注册）
  未做；Mac/Windows 实机登录门手感、通配域名+TLS 下 cookie
  Secure 形态未实测。

## API Keys（2027-01-01，夜间第 7 刀，Linux VM + headless Chromium）

- 项目级服务端密钥 `jm_key_…`（256 bit）：Console「API Keys」页或
  主令牌 API 创建（名称/scope 子集/可选过期），明文只显示一次，
  system.db 只存 SHA-256 哈希+前缀+末四位；列表见状态/创建/
  最后使用/过期，撤销即时失效。scope 取 KNOWN_PERMISSIONS 子集。
- 鉴权接入数据/fn/AI/realtime：越 project 403、超 scope 403、
  未知/撤销/过期 401；realtime 按 scope 过滤事件。语义：API key
  是机器凭证，旁路该 project 的 require_auth 用户门但 scope
  受限（文档化于 apikeys.rs/deploy-daemon.md/SDK 注释）；不能
  管理密钥/APP/Console/MCP。创建/撤销/使用/拒绝入统一日志
  （source=apikey，不记明文，日志脱敏覆盖 jm_key_ 形态）。
- `scripts/verify_apikeys.py` 全过：空/未知 scope 与空名 400、
  无 CSRF 403、创建明文一次、列表无明文/哈希、scope 内读写、
  scope 外 403、跨 project 403、未知 401、last_used_at、fn/AI
  scope 门、密钥不能建密钥/进 Console、require_auth 开时 APP
  令牌 401 而 key 旁路且仍 scope 受限、过期/撤销即时 401、
  审计日志四类事件且无明文；headless Chromium Console 创建
  密钥见一次性明文面板，截图 `screenshots/42-console-apikeys.png`
  已读图。回归：`cargo test --workspace` 零警告 49 tests；
  `verify_user_auth.py`、`verify_console_standalone.py` 全过。
- 未验证/后续：按 key 限流、IP 白名单未做；Mac/Windows 实机
  Console 手感未验。

## 下载管理 + 页内查找 + 缩放（2027-01-01，Linux VM + Xvfb）

- 下载：CEF DownloadHandler 接管（仅内容标签），无保存对话框直落
  系统 ~/Downloads（JM_DOWNLOAD_DIR 可覆盖，兜底数据目录
  downloads/），文件名消毒防路径穿越、同名自动 `(1)` 去重。
  记录持久化 `<data-dir>/downloads.json`（进度/速度/完成/取消/
  中断，重启遗留 in_progress 标 interrupted）；工具栏下载按钮带
  进行中徽标，Ctrl/Cmd+J 或按钮开 base://downloads 页（进度条、
  取消、打开文件、所在目录、删记录不删文件、清除已完成）。
  打开/定位只用宿主侧记录路径，页面只能传记录 id。
- 页内查找：Ctrl/Cmd+F 开 chrome 查找栏（宿主撑高 chrome 视图），
  输入即搜、计数 `当前/总数`、Enter/Shift+Enter 与上下按钮跳转、
  无结果红字、Esc 关闭并清除高亮；切标签自动重搜。CEF 新搜索
  只计数不激活匹配（ordinal=0），宿主补发 find_next 激活第一个。
- 缩放：Ctrl/Cmd +/-/0 按 Chrome 步进（25%–500%），地址栏旁
  百分比胶囊（非 100% 显示、点击恢复），按站点 host 记忆存
  browser.json，导航时重应用；base:// 页不缩放。
- 桥权限：find/zoom 仅 chrome 视图与内部快捷键；下载记录命令
  仅 base://downloads 页；网页与其它 base 页均被拒（实测）。
- 验证：`cargo build/test --workspace` 零警告；xvfb 真外壳 +
  `scripts/verify_downloads_find_zoom.py`（自带 8898 测试服务器）
  全过：点链接下载文件落盘内容断言、下载页完成记录、慢速下载
  徽标+页面取消、真实 Ctrl+F 键事件开查找栏、计数 1/3→2/3→
  3/3→2/3、无结果、Esc 关闭、缩放 125%（页面 devicePixelRatio
  =1.25）、异 host 100%、回原 host 125% 记忆、点击恢复、桥
  越权拒绝、启动器/历史回归。截图 46-downloads、47-find-bar、
  48-zoom 已读图。
- 未验证：Mac/Windows 打开文件/所在目录命令（open -R /
  explorer /select / xdg-open 代码已分平台，未实机）、真实
  ~/Downloads 落盘（测试用 JM_DOWNLOAD_DIR）、大文件/断点续传
  （CEF 无续传 UI）、Mac Cmd+F/J/+/- 手感。

## Agent 对话式侧边栏 + 多步工具链（夜间第 12 刀，2027-01-01）

- 侧边栏改对话式：消息流（历史保留、可清空）、工具/计划卡片
  内嵌结果、当前页上下文卡片、快捷 chips、手动工具折叠区。
- 多步计划：contracts `validate_agent_plan`（steps 上限 8、整链
  校验）+ `parse_agent_plan_instruction` 确定性链；LLM 规划器
  输出 `{"steps":[...]}`（裸单调用兼容为 1 步）；含写步一次
  确认整链，逐步 step_start/done/failed 进度事件，失败停步、
  `resume_from` 从该步重试（提取上下文宿主保留）；
  `save_to_bitable.from_previous` 消费上一步提取并写数据分叉
  待审查（衔接第 11 刀），主数据合并前不变。
- 流式占位：规划说明走 stream 事件分段渲染，UI 明确标注
  「本地分段渲染（网关真流式待接入）」，形状预留给第 14 刀。
- 验证：`cargo build/test --workspace` 零警告 61 tests；xvfb
  真外壳 + mock LLM `scripts/verify_agent_plan.py` 全过：chip
  确定性计划取消不写分叉、自由文本 LLM 计划+流式标注、一次
  确认 extract→save 分叉、API 合并后记录回读、失败停步→修
  页面→重试完成、历史保留；截图 49-agent-plan 已读图。
  回归 `scripts/verify_agent.py` 全过。
- 未验证：真实模型规划质量（mock 证明链路与校验）、Mac/Windows
  侧边栏手感、对话历史跨重启持久化（当前会话内保留）。

## 夜间第 13 刀：Webhooks 出站 + 邮件发送（2027-01-01）

- 新模块 `crates/jm-daemon/src/messaging.rs`：project 级 webhook
  订阅（document/kv/user/task 事件+通配）、HMAC-SHA256 签名
  （`X-JM-Signature`，RFC4231 向量单测）、指数退避重试 5 次、
  投递日志（环形 500/project）、重启续投；SSRF 复用 jm-headless
  `validate_outbound_url`（创建+每次投递前复检、不跟重定向，
  `allow_private` 仅 Console 可设，APP/API key 传入一律忽略）。
- 邮件：SMTP 配置 Console「消息」页/`smtp.json`(0600)/`JM_SMTP_*`，
  明文/STARTTLS/隐式 TLS（rustls+webpki roots）、AUTH PLAIN/LOGIN、
  `{{变量}}` 模板（缺变量明确 400）、发送日志+60 封/小时/project
  限速、未配置 503 `mail_not_configured`。新权限 `webhooks`/
  `mail.send`（KNOWN_PERMISSIONS、Playground 沙盒、API key scope
  自动含）；SDK `base.webhooks`/`base.mail`、函数内
  `base.mail.send`、Playground 示例、多维表格自动化 webhook
  接回（manifest 加 `webhooks`，api.ts 走 daemon trigger）。
- 验证：`cargo build/test --workspace` 零警告 66 tests；
  `scripts/verify_messaging.py` 全过——未配置 503、回环/元数据
  SSRF 拒绝（数据 API 与 Console 无 allow_private 均拒）、
  Console 订阅投递 document.created/kv.set/user.created 且
  接收端 HMAC 验签通过、失败两次后第三次成功且投递日志
  attempts=3、task.succeeded 事件、SMTP mock 收信断言
  （AUTH PLAIN/MAIL FROM/RCPT/模板渲染/RFC2047 主题）、
  缺变量 400 且无 SMTP 流量、发送日志、Console「消息」页
  截图 32 已读图。多维表格 build+tsc 干净。
- 未验证：真实 SMTP 服务商（STARTTLS/隐式 TLS 只验代码路径，
  mock 为明文）、真实公网 webhook 接收端、Mac/Windows。

## 夜间第 14 刀：AI 网关流式 + 用量 + 多模型 profile（2027-01-01）

- 新模块 `crates/jm-daemon/src/ai.rs`：`POST /api/ai/chat/stream`
  SSE 真流式透传上游增量（start/delta/done/error 事件，
  `stream_options.include_usage` 取上游 usage，400 时自动降级
  重试；有界 channel，客户端断开即停读并 drop 上游响应取消
  生成）。多模型命名 profile（ai.json `profiles` +
  `default_profile`，顶层配置即 `default`，`JM_AI_*` 只覆盖它；
  APP 只能用默认 profile，其他须 manifest `ai_profiles` 声明，
  API key 限默认，master 全通；函数内 `base.ai.chat` 支持
  `profile` 选项）。用量落账 system.db `ai_usage`（每次调用
  一行：project/caller/profile/模型/流式/成功/延迟/token，
  上游 usage 优先、无则 chars/4 估算并标注，90 天环形清理；
  appgen/函数调用同样落账），Console AI 页 profile 编辑器 +
  用量卡片（近 7 天总量/成功率/token/平均延迟、按 APP 与
  profile 分解、日趋势柱）。
- SDK `base.ai.chatStream(messages, {onDelta, profile, signal})`，
  `chat` 支持 `profile`。侧边栏规划改走真流式（shell 新增
  POST SSE 客户端，delta 到达即 append，完成以 summary 替换
  原始 JSON，本地分段标注与打字机重分段已删除）；多维表格
  AI 简报流式渲染（`generateAIDigestApi` onDelta 增量预览）。
  mock LLM 支持流式分片/中途错误/慢速流与 usage。
- 验证：`cargo build/test --workspace` 零警告 69 tests；
  `scripts/verify_ai_stream.py` 全过——非流式回归、stream
  事件顺序与 delta 拼接==done 内容、上游 usage、中途错误
  事件、客户端断开后 mock 收到上游取消且用量记
  client_disconnected、profile 保存/默认切换/密钥不回显、
  APP 令牌默认 profile 可用而未声明 profile 403、用量行与
  Console 汇总断言、node SDK chatStream。xvfb 真外壳
  `scripts/verify_agent_plan.py` 全过（断言更新为无本地分段
  标注、规划 summary 出现），截图 50-ai-stream、
  51-console-ai-usage 已读图。多维表格 tsc+build 干净。
- 未验证：真实模型流式（mock 证明链路；不同服务商
  stream_options 兼容靠 400 降级）、Mac/Windows 侧边栏手感、
  配额限额未做（只有计量）。

## 夜间第 15 刀：任务引擎增强（2027-01-01）

- 失败重试：`max_retries`（0-10）+ `retry_backoff_secs` 指数退避
  （翻倍、上限 3600s、无抖动），每次尝试一条带 `attempt` 的
  run 记录；重试期间占并发名额，最终结果才发 task.* webhook
  与汇总日志，逐次失败记 warn 日志。
- cron 时区：`schedule.timezone` IANA 名（chrono-tz），不填默认
  系统时区（`JM_TIMEZONE` 优先，iana-time-zone 探测）并落库为
  显式值；老任务 timezone NULL 保持 UTC。DST 春跳不存在时刻
  当天跳过、秋叠重复时刻只在第一次触发（单元测试覆盖
  America/New_York 2026 两次切换 + Asia/Shanghai 跨时区）。
- 单次超时 `timeout_secs`（默认 300）：工作线程 + recv_timeout，
  超时记 failed 释放名额，底层不强杀（QuickJS deadline / HTTP
  超时兜底），重试可能与僵尸尝试短暂重叠，已文档化。
- 并发上限 `JM_MAX_CONCURRENT_JOBS`（默认 4）：到期任务超限
  顺延下一 tick 不丢弃，手动运行超限 429，同任务不重叠 409。
- Console 任务管理完整版：创建/编辑/启停/删除/手动触发/
  下次运行预览（`POST /api/console/jobs/preview`）/运行历史
  详情（attempt/时长/log/result）；manifest 任务仅可启停
  （编辑/删除 409）。REST 新增 `PUT/PATCH .../jobs/{id}` 部分
  更新与 `POST .../jobs/preview`；SDK `base.tasks.update/preview`。
- 验证：`cargo build/test --workspace` 零警告 72 tests；
  `scripts/verify_tasks.py` 全过——manifest 同步带时区/重试/
  超时、默认时区落库、preview 与 zoneinfo 对照（上海/纽约）、
  flaky 两次失败后成功（attempt 1/2/3 记录、退避 1+2s 计时
  断言）、always-fail 耗尽重试、3s handler 被 1s 超时切断、
  并发满手动 429 + 到期任务顺延后运行、Console UI 建任务
  （含预览）→触发→历史详情，截图 52-console-jobs 已读图。
  回归 `verify_mcp.py`、`verify_console_standalone.py` 全过。
- 未验证：Mac/Windows 系统时区探测实机、真实服务器长时调度。

## 夜间第 16 刀：Playground 升级（2027-01-01）

- 结果表格渲染：console.log/return 的数组对象自动渲染为表格
  （列并集、行列计数），每块可切 JSON/表格；标量保持文本。
- 请求历史：每次经宿主代理的 base 调用记录方法/路径/状态/
  耗时（上限 100），输出区下方列表可逐条回放（同 project/
  body 重发，结果打回控制台），可清空。令牌仍只在宿主，
  历史只存路径与请求体，不含令牌。
- 片段管理增强：搜索过滤（计数 n/总数）、重命名（载入后改
  名）、导出全部为 jmspace-snippets.json、导入 JSON（兼容
  {snippets:{}} 与裸映射），仍存 playground 沙盒 KV。
- 编辑器增强：轻量语法高亮（注释/字符串/关键字/base/数字，
  透明 textarea 叠 pre 实现）、括号匹配高亮、括号引号自动
  闭合与打过闭合符、Ctrl/Cmd+S 保存片段。
- 示例补齐：backup（创建/改动/恢复/列表/计划，沙盒权限新增
  data.backup）、apikey 说明（Console 建 Key、服务端
  JM_API_KEY 用法、管理接口对页面拒绝实证）、ai-stream
  （onDelta 块数+usage，注明宿主代理整包回调、真实 APP 真
  流式）；tasks 示例补 max_retries/retry_backoff_secs/
  timeout_secs、cron+Asia/Shanghai 时区、tasks.update。
  base 新增 backup.*、ai.chatStream、tasks.update。
- 验证：cargo build/test --workspace 零警告 72 tests；
  xvfb 真外壳 + mock 模型 verify_settings_playground
  phase1/phase2 全过——14 个示例逐个真跑断言（health/kv/
  collections/文件/AI/query-search/auth/realtime/messaging/
  backup/apikey/ai-stream/fn/tasks）、表格渲染与切换、高亮
  token 与括号匹配、请求历史行数与回放、片段搜索/重命名/
  导出/导入/Ctrl+S、重启片段与 AI 配置保留；截图
  32-playground-upgraded 已读图。
- 未验证：Mac/Windows 实机编辑器手感与 Cmd+S、真实模型流式。

## 夜间第 19 刀：APP 商店页（2027-01-01）

- base://store 商店页（启动器入口）：精选目录随 daemon 二进制
  嵌入（store/catalog.json + CRM/记账/习惯打卡三个单文件模板，
  离线可用），一键安装→待批准→商店内批准→打开可用；卡片显示
  已安装版本、审批状态、目录版本更高时的可更新提示与来源标注。
- URL 安装（https zip）与 GitHub 安装（owner/repo[@ref]/URL，
  codeload zipball，main→master 回退）：SSRF 校验（拒私网/元数据/
  带凭证 URL）、重定向逐跳复检、64MB 流式上限，zip 复用
  zip-slip/大小/文件数防护；三来源与本地导入/AI/MCP 共用同一
  安装漏斗与权限审批链，source/origin 由 daemon 盖章。
- 验证：xvfb 真外壳 verify_store 全过——目录 API 主令牌专属、
  商店渲染、CRM 一键装→批准→录客户刷新持久化、本地 HTTP 模拟
  URL/GitHub zip 安装、恶意 zip-slip 拒绝且无逃逸文件、scheme/
  凭证/repo 形状/未知目录拒绝；截图 57-store、58-store-crm
  已读图；verify_install_origin 回归全过。
- 未验证：真实 https/GitHub codeload 下载（本地服务模拟）、
  Mac/Windows 实机商店手感。

## 夜间第 29 刀：全面自测轮（2027-01-01）

一键全量：`python3 scripts/verify_all.py`（新增）。编排顺序：
cargo build/test --workspace → SDK integration/scaffold →
19 个 daemon-only verify 脚本（各自 scratch port/data dir）→
11 个外壳脚本（托管 harness：Xvfb :99 1400x950、mock_llm
11499、8899 静态服务供 agent 测试页与 Alpha/Beta 页——
verify_store 自绑 8899 时暂停、每脚本全新 shell+JM_DATA_DIR；
settings_playground 与 package 跑 phase1→重启→phase2，
package 用最新 dist-package Linux 包、无包时 SKIP，
--strict 时 SKIP 算失败）。汇总表 + 退出码（有 FAIL 为 1），
日志在 /tmp/jm-verify-all/logs/。端口 8787/8899/9222/11499
被占时报错退出，不杀外部进程。

最终全量结果（Linux VM）：**PASS=36 FAIL=0**，exit 0。
cargo-test 88 passed；SDK 两套全过；daemon 脚本 19/19；
外壳脚本 11/11（含两组 phase1/phase2）。最慢 verify_realtime
46s、verify_user_auth 24s、verify_settings_playground-phase1
20s、verify_ui 19s。

首轮暴露 6 个失败，逐个定位修复（产品 bug 优先）：

- **verify_realtime doc stable（第 26 刀既有失败）= 产品 bug**：
  bitable 回声写回。根因三处：saveTimerRef 触发后不置 null，
  realtime handler 误判「本地编辑在途」丢弃远程变更；
  hydrate 后 autosave 把已持久化文档写回 bump updatedAt；
  suppress 布尔在两次 apply 间竞态。修：timer 触发/清理置
  null；hydrate/realtime/resync 以文档 identity
  （id+updatedAt）标记已应用，autosave 跳过该文档。
  脚本另加 CHURN 字段诊断输出（断言强度不变）。
- **verify_appgen = 产品 bug**：侧边栏 draft 卡片在对话历史
  累积且共用 id="draft-save"，getElementById 命中最旧卡片，
  修订版保存点的是 v1 草稿。修：改 class、点击后禁用
  保存/放弃与回滚按钮；脚本点最后一个未禁用按钮。
  另脚本等待条件「修订版」会误中生成中提示行，改等 v0.1.1。
- **verify_oauth = 脚本竞态**：跳转中 document.body 为 null，
  Cdp.wait_for 的 eval 抛错即失败。修：异常视为未就绪重试，
  条件仍须在超时前成立（强度不降）；同一潜伏竞态在 12 份
  Cdp.wait_for 副本统一修复。
- **verify_logs = 脚本竞态**：日志异步批量 writer 落库有
  延迟，备份日志断言单次读取。改 wait_logs 等待（与
  function/task 断言一致）。
- **verify_install_origin = 脚本竞态**：导航 commit 时 target
  URL 瞬时为 ''，ws_for 二次查找落空。改经 wait_for 读
  origin（与 bitable 检查一致）。
- **verify_package-phase1 = harness 环境错误**：verify_all
  给打包外壳注入了 JM_AI_*，首运行设置页显示已配置而非
  未配置。修：package 运行剥离 JM_AI_*（phase1 自行保存
  mock 配置）。

未验证：Mac/Windows 实机全量（harness 为 Linux/Xvfb）、
打包包为既有 dist-package 构建（非本轮重打，含侧边栏
修复前的外壳；下次 package.sh 后自动覆盖）。

## 复制粘贴修复（2027-01-01，zhao Mac 实测反馈）

根因：Alloy 外壳没有原生 Edit 菜单。macOS 上 Cmd+C/V 靠主菜单
key equivalent 派发，但包内没有 MainMenu.nib（mac.rs 的
loadNibNamed 静默失败），Ctrl 又不是 Blink Mac 键绑定的编辑
修饰键，于是 Cmd/Ctrl 在地址栏与 APP 页双双失效（Linux 上
Ctrl 由 Blink 原生处理、Cmd 无效，基线脚本实测）。

修：`on_pre_key_event` 宿主拦截 Cmd/Ctrl+C/X/V/A/Z/Y
（Shift+Z 重做、Shift+V 粘贴并匹配样式，Alt 组合放行给页面），
调焦点 frame 的 edit commands 并吞键，避免渲染器再处理一遍
导致双粘贴。代价：页面收不到这组组合的 keydown，无法
preventDefault 自定义（与原生浏览器菜单派发一致量级）。

验证：新增 `scripts/verify_clipboard.py`（已入 verify_all
外壳组），CDP 真实按键路径断言地址栏/页面输入框与文本选区/
侧边栏/Playground 编辑器的 Ctrl 与 Cmd 两套
select-all/copy/paste/cut、undo/redo、跨视图粘贴，全过；
verify_ui、verify_downloads_find_zoom 回归全过。
未验证：Mac 实机 Cmd 手感与 IME 组合中按 Cmd+C 的行为。
