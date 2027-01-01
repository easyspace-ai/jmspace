# FAQ

**jm-daemon 和 jmspace 浏览器是什么关系？**
daemon 是独立 BaaS 后端，浏览器只是它的一个集成客户端。
只跑 daemon + 普通浏览器，APP、Console、API 全部可用；
多维表格可以脱离浏览器单独部署到服务器。

**和 Appwrite / Forkbase / PocketBase 比？**
功能面按 Appwrite/Forkbase 对照补齐（Auth/Databases/
Storage/Functions/Realtime/Messaging/MCP/Console），
体重是 PocketBase 式单二进制 + SQLite；差异化在 APP
权限审批、AI 生成 APP、MCP 写操作待批准 + fork 审查。
逐项对照见[路线图](../daemon-baas-roadmap.md)。
明确不做多租户计费、移动 SDK、Postgres 兼容。

**数据存在哪？怎么备份/迁移？**
每 project 一个 SQLite 文件在 `<data-dir>/projects/`。
项目级用 `.jmbak` 快照（Console/API/定时/WebDAV），
整机迁移停 daemon 整目录拷贝。见
[部署与运维](deploy-ops.md#备份与恢复)。

**主令牌丢了/泄露了怎么办？**
停 daemon，删 `<data-dir>/master-token`，重启生成新令牌。
APP 能力令牌随之轮换（刷新页面即得新令牌），Console
需重新登录，API key 与用户 session 不受影响。

**为什么域名访问 403？**
Host 守卫默认只放行 loopback。服务器部署加
`--allowed-hosts 你的域名`，反代透传 Host。

**单域模式安全吗？**
`--single-domain` 下所有 APP 同源，APP 页能读到彼此注入
的能力令牌。只部署自己信任的 APP 时可用；有通配 DNS
条件优先每 APP 子域名。

**APP 令牌在页面里，会不会被偷？**
能力令牌只能访问自己 project、只能用已批准权限，且
每 APP 独立 origin 隔离；它等同「这个 APP 的公开凭证」。
对外服务再开 `require_auth`，数据还要用户登录。
主令牌和 API key 永远不要进前端。

**终端用户和 Console 登录是一回事吗？**
不是。Console 用主令牌，是管理员入口；终端用户是每
project 独立的邮箱账号体系，给 APP 的使用者用。

**注册默认 open，公网部署要注意什么？**
Console「用户」页把注册策略改 invite/closed，打开
`require_auth`，配 SMTP 后邮箱验证策略可设 required。

**函数里能用 npm 包 / async 吗？**
不能。QuickJS 沙盒、无 require、handler 必须同步。
共享代码用 `functions/lib/` 相对 import；出站请求用
`base.fetch`（白名单）。

**导入的 APP 为什么后端函数不跑？**
已知限制：函数只从内置 apps 目录加载，用户区 APP 的
`functions/` 目前不被加载。见
[APP 开发指南](app-dev.md#后端函数)。

**Realtime 断线会丢事件吗？**
内存环保留最近 2048 个事件，重连带 `Last-Event-ID`
自动补发；窗口已过发 `resync`，客户端应全量刷新。
daemon 重启丢回放历史。

**AI 模型怎么配？密钥安全吗？**
Console「AI」页、`ai.json` 或 `JM_AI_*` 环境变量，
OpenAI 兼容接口（本地 Ollama 亦可）。密钥只存 daemon，
永不下发页面；APP 默认只能用默认 profile，命名 profile
须 manifest `ai_profiles` 列名。

**任务错过时间会补跑吗？**
不会，错过即跳过（防补跑风暴）。失败重试按
`max_retries` + 退避执行，每次尝试有运行记录。

**怎么让外部 AI（Claude Code / Cursor）接入？**
Console「MCP」页打开开关、复制客户端配置；外部 AI 可
读数据、提交 APP/写数据/建任务，写操作全部待你批准。
规范见仓库 `skills/jmspace/SKILL.md`。

**性能量级？**
本机 release 压测（tmpfs、关限流）：10 万文档字段查询
p50 约 3ms 量级、列表分页亚毫秒。方法与全表见
[性能报告](../perf-2027-01-01.md)，数字偏 CPU 上限，
生产以自己机器为准。
