# jm-daemon BaaS 功能对照与路线图

定位（2027-01-01）：**jm-daemon 是独立 BaaS 项目**，参考 Forkbase / Appwrite
的功能面；jmspace 浏览器外壳只是它的一个集成客户端。daemon 可脱离外壳单独
部署到服务器（多维表格等 APP 随之独立部署，见 `docs/deploy-daemon.md`），
也可被普通浏览器、SDK、外部 AI（MCP）直接使用。

本文基于对当前代码的实查（`crates/jm-daemon/src/{main,functions,tasks,
install,appgen,mcp}.rs`、Console 见 `console.rs`），不是凭印象。状态口径：

- **已有**：端到端可用，有验证记录（`docs/verification.md`）。
- **部分**：有骨架或子集，缺关键环节，注明缺什么。
- **缺失**：没有实现。
- **不做**：明确不做，注明理由（多为本地单用户定位与 Appwrite 云形态的差异）。

## 对照表

| 能力 | Appwrite | Forkbase | jm-daemon 现状 | 状态 |
|---|---|---|---|---|
| 管理后台 Console | 有（Web） | 有 | daemon 托管 `/console`：总览/数据浏览器/APP/任务/MCP/AI，主令牌登录换 HttpOnly session | 已有（本轮） |
| 用户认证 Auth（注册/登录/会话/OAuth/邮箱验证） | 有 | 有 | 每 project 独立用户库（邮箱+argon2id、admin/member、session 哈希存储可撤销、登录限速、防枚举）；`require_auth` 开关（manifest/Console）开启后数据/fn/AI 须带用户 session；Console 用户管理；SDK `base.auth`；函数内 `base.user`；邮箱验证（可选/必须策略）+邮件找回密码+注册策略（开放/邀请码/关闭，Console 生成邀请码），无 SMTP 时明确降级手动验证/重置。OAuth2/OIDC 登录（GitHub/Google 预设+自定义 issuer discovery，授权码+PKCE+state cookie，Console 配置、secret 不回显，同邮箱双验证才合并） | 部分（核心已有） |
| API Keys（可吊销、多把、限权） | 有 | 有 | 项目级 `jm_key_…` 密钥：Console 创建（名称/scope 子集/过期，明文只显示一次、哈希存储）、列表见前缀+末四位/最后使用、撤销即时失效；数据/fn/AI/realtime 鉴权接入，越 project/超 scope 403，过期/撤销 401；旁路 require_auth 用户门但 scope 受限；审计入统一日志（不记明文）；主令牌降为 break-glass | 已有 |
| 数据库 Databases（表/文档 CRUD、查询、索引、关系） | 有（文档库） | 有（Postgres/自研引擎） | 每 project 一个 SQLite：KV + 文档 collections（整存 JSON 文档）；字段查询（where eq/ne/gt/gte/lt/lte/contains/in、嵌套路径、orderBy/limit/offset/count，参数绑定防注入）+ FTS5 全文搜索（trigram，中文子串可搜、<3 字回退扫描）；无关系/字段索引（查询全表扫描） | 部分（查询已有） |
| SQL 直查 | 无（走 API） | 有（Postgres） | 无；SQLite 文件可离线打开，但无 API | 缺失 |
| 全文搜索 FTS | 部分 | 部分 | FTS5 trigram 索引（文档字符串值递归抽取，增删改同步、存量自动回填），Console 数据浏览器/Playground/SDK/函数内均可搜 | 已有 |
| 存储 Storage（文件上传/下载、桶、权限） | 有 | 有 | 每 project 文件上传（data-URL）/下载、Console 列表/下载/删除；无分片/直传/图片变换/桶级权限 | 部分 |
| 函数 Functions（服务端 JS、触发器） | 有 | 有（jobs 里的 TS/Python） | QuickJS 沙箱自定义路由 `/fn/<path>` + 定时 handler，能力 API 复检、fetch 白名单、资源限额、热重载 | 已有 |
| 站点托管 Sites（静态前端托管） | 有 | 部分 | APP 静态托管：每 APP 独立 origin（`<app>.localhost`/通配域名）或单域回退模式；SPA fallback、CSP（AI/MCP APP） | 已有 |
| 定时/后台任务 Jobs（cron、重试、队列） | 部分（函数触发） | 有（durable steps） | cron（IANA 时区/DST）+ interval、function/crawl 两类、运行历史（逐 attempt）、失败重试指数退避、单次超时、全局并发上限、missed 不补跑、同 job 不重叠、Console 完整任务管理；无队列优先级/durable step | 部分 |
| 爬虫/无头浏览器任务 | 无 | 无 | HTTP 抓取+HTML 提取（不跑 JS），SSRF 防护；Obscura 未接（触发条件已记录） | 部分 |
| Realtime（订阅数据变更推送） | 有 | 有 | SSE 变更流 `GET /api/projects/<p>/realtime`：文档/KV 增删改事件按 project+权限（data.collections/data.kv）+collection 过滤、Last-Event-ID 环形补发（2048 条）/gap 时 resync、心跳、慢消费者有界队列丢弃重连、origin 回声抑制；SDK `base.realtime.subscribe`、Playground 示例、多维表格跨窗口实时刷新 | 已有 |
| 消息 Messaging（邮件/短信/推送） | 有 | 部分 | 出站 webhook：project 订阅 document/kv/user/task 事件、HMAC-SHA256 签名、指数退避重试 5 次、投递日志、SSRF 校验（复用 headless 私网拒绝，私网仅 Console 可放行）、Console「消息」页；邮件：SMTP 配置存 daemon（Console/smtp.json/JM_SMTP_*，明文/STARTTLS/隐式 TLS）、`mail.send` 权限、`{{变量}}` 模板、发送日志+限速、未配置明确 503；SDK `base.webhooks`/`base.mail`、函数内 `base.mail.send`、多维表格自动化 webhook 接回。无短信/推送/系统通知 | 部分（webhook+邮件已有） |
| AI 网关（统一模型配置/密钥保管） | 无（靠函数） | 部分（agent 向） | 已有：OpenAI 兼容、密钥只在 daemon、按 `ai.chat` 权限复检、SSE 真流式、多模型 profile、用量统计（Console 近 7 天）；无配额限额 | 已有 |
| MCP（外部 AI 接入） | 有 | 有 | 已有且更严：读直通、写/装 APP/建任务进待批准队列、审计日志、开关默认关 | 已有 |
| Agent 数据 fork/merge/undo | 无 | 有（招牌能力） | 有：CoW 影子变更集分叉（非整库拷贝，选型见 forks.rs），字段级 diff、冲突策略（fail/分叉覆盖/保留主数据）、逐文档 undo；MCP write_data 与 Agent 存多维表格先走分叉，Console 分叉审查页 | 已有 |
| APP 安装/权限审批 | 无（项目制） | 无 | 已有：zip/目录导入、manifest 权限声明、用户批准、令牌按批准集派生、卸载保/删数据 | 已有（差异化） |
| AI 实时生成 APP | 无 | 部分 | 已有：生成→预览→确认安装、修订备份/回滚、静态安全检查 | 已有（差异化） |
| 备份/恢复 | 有（云） | 部分 | 项目级 .jmbak 快照包（VACUUM INTO 在线快照+附件+SHA256 清单）、恢复前自动留底+原子替换、定时备份轮转、导出/导入、Console 备份页、`data.backup` 权限+SDK `base.backup` | 已有 |
| 日志/可观测（请求日志、函数日志、审计） | 有 | 有 | 统一日志落 system.db `logs` 表（HTTP 请求方法/路径/状态/耗时、函数 `base.log`、任务结果、MCP 审计、认证、备份事件），有界通道+后台批量写、环形保留（`JM_LOG_MAX_ROWS` 默认 5 万）、敏感字段脱敏；Console 日志页过滤/自动刷新/详情，`GET /api/logs` 主令牌查询，SDK 不暴露。仍缺指标聚合/告警 | 已有 |
| 多租户/团队/项目成员权限 | 有 | 有 | 单用户本地定位；project 隔离是数据隔离不是租户 | 不做（现阶段） |
| 托管云/计费/配额 | 有 | 有（FSL 限制竞品托管） | 本地优先、单二进制自托管 | 不做 |
| 移动 SDK（iOS/Android/Flutter） | 有 | 无 | 只有 JS SDK（`packages/sdk`） | 不做（现阶段） |

## 缺失/部分项的实现顺序

排序原则：先补「独立部署到服务器后立刻会疼」的，再补「Forkbase/Appwrite
对照里的大件」，最后差异化。每一项落地时同步更新本表状态。

1. ~~**用户认证（终端用户账号）**~~ — 已落地（2027-01-01）：每 project
   用户表（邮箱+argon2id、admin/member、首个用户为 admin）、session
   哈希存储+过期+可撤销、登录限速与防枚举、`require_auth` 开关
   （manifest 声明或 Console 按 project 覆盖）开启后数据/fn/AI 接口
   须带用户 session、Console 用户管理、SDK `base.auth`、函数内
   `base.user`、多维表格登录门；第 20 刀补邮箱验证（off/optional/
   required 策略、验证链接 token 哈希+24h+一次性）、邮件找回密码
   （防枚举统一响应、重置 token 1h 一次性、重置撤销全部 session）、
   注册策略 open/invite/closed（邀请码 Console 生成、哈希存储、
   次数/过期/撤销）、无 SMTP 明确降级（required 自动降级、
   Console 手动验证/重置）。仍缺：数据按用户行级隔离
   （owner 字段）——排在本表后续项之后按需做。
2. ~~**备份/恢复 API**~~ — 已落地（夜间第 3 刀）：`.jmbak` 单文件包
   （manifest 清单+SHA256、VACUUM INTO 在线快照、附件文件）、恢复
   校验先行+恢复前自动留底+原子替换回滚、定时备份+保留轮转、
   导出/导入、Console 备份页、多维表格快照接回。仍缺：异地/对象
   存储备份目标（S3/WebDAV）、增量备份。
3. ~~**日志与可观测**~~ — 已落地（夜间第 4 刀）：统一日志
   （HTTP/函数/任务/MCP/认证/备份）落 system.db 环形保留，
   Console 日志页按级别/来源/project/关键词/时间过滤+自动刷新，
   总览近 24h error/warn 卡片。仍缺：指标聚合（请求数/错误率趋势）、
   告警、日志导出。
4. ~~**Realtime**~~ — 已落地（夜间第 5 刀）：SSE 变更流
   （collections/KV 增删改、project+权限+collection 过滤、
   Last-Event-ID 补发/resync、心跳、慢消费者丢弃重连、origin
   回声抑制），SDK `base.realtime.subscribe`、Playground 桥接
   示例、多维表格跨窗口实时刷新。仍缺：presence（在线成员）、
   任务完成等非数据事件、WebSocket 双向通道。
5. ~~**API Keys**~~ — 已落地（夜间第 7 刀）：项目级 `jm_key_…`
   密钥（scope 子集/过期/即时撤销/明文只显示一次/哈希存储）、
   数据/fn/AI/realtime 鉴权、Console API Keys 页、审计日志、
   SDK 服务端用法文档。仍缺：按 key 限流、IP 白名单。
6. ~~**FTS + 字段查询**~~ — 已落地（夜间第 8 刀）：where 操作符/
   嵌套路径/orderBy/分页/count（参数绑定、类型守卫）、FTS5 trigram
   全文搜索（中文取舍见 query.rs 模块文档）、Console 搜索+字段过滤、
   SDK/Playground/函数内 `query()`/`search()`。仍缺：SQL 只读直查
   逃生口、字段索引（大集合查询为全表扫描）。
7. ~~**Agent fork/merge/undo**~~ — 已落地：CoW 影子变更集（首次触碰
   捕获 base 值），字段级 diff、冲突三策略、逐文档 undo；MCP 待批准项
   与分叉同一审查单元（批准=合并、拒绝=丢弃），Agent 存多维表格走
   分叉，Console「分叉审查」页。仍缺：文件/blob 分叉、跨 project 分叉。
8. ~~**Messaging/通知**~~ — 已落地（夜间第 13 刀）：出站 webhook
   （project 订阅 document/kv/user/task 事件、HMAC 签名、退避重试、
   投递日志、SSRF 校验、Console「消息」页）+ SMTP 邮件
   （`mail.send` 权限、模板变量、发送日志/限速、未配置明确错误），
   SDK/Playground/函数内 `base.mail.send`，多维表格自动化 webhook
   接回；验证/找回邮件走同一管线。仍缺：短信/推送、本地系统通知（外壳）
   （可基于此做）。
9. ~~**AI 网关补强**~~ — 已落地（夜间第 14 刀）：SSE 真流式
   （`/api/ai/chat/stream`，断开取消上游）、多模型命名 profile
   （manifest `ai_profiles` 限定 APP 可选范围）、用量落账
   （system.db `ai_usage`，Console AI 页近 7 天卡片/分解/趋势）、
   SDK `base.ai.chatStream`、侧边栏规划与多维表格简报真流式。
   仍缺：配额/限额 enforcement。
10. ~~**任务引擎补强**~~ — 已落地（夜间第 15 刀）：失败重试
    （max_retries+指数退避+逐 attempt 运行记录）、cron IANA 时区
    （默认系统时区、DST 春跳跳过/秋叠只触发一次）、单次超时、
    全局并发上限（顺延/429）、Console 完整任务管理（创建/编辑/
    启停/删除/触发/下次运行预览/历史详情）。仍缺：Obscura 接入
    （JS 渲染抓取，触发条件见 `crates/jm-headless` 文档）、
    队列优先级/durable step。

## 明确不做 / 暂缓

- 多租户计费托管云：与本地优先定位冲突；真要做是另一个产品形态。
- 移动原生 SDK：APP 形态是 Web 前端+SDK，移动端走 WebView/PWA。
- Postgres 兼容层：每 project SQLite 是隔离/备份/ fork 的根基，
  不为兼容 Supabase 形态牺牲它；SQL 直查只做 SQLite 方言。
