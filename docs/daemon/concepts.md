# 核心概念

## Project

数据隔离的基本单位。一个 project = 一个 SQLite 文件
（`<data-dir>/projects/<project>.db`，WAL 模式）+ 一个附件目录
（`projects/<project>-files/`）。KV、collections、文件、终端
用户都在 project 库内，跨 project 物理不通；备份、恢复、
删除都以 project 为粒度。

project id：1–64 字符，ASCII 字母数字/`-`/`_`。不需要预先
创建，首次写入自动建库。已安装 APP 的 project 就是它的
app id；脚本/服务端也可以用任意 project 名直接调数据 API
（主令牌或 API key）。

系统级状态（任务、日志、API keys、Console session、MCP 队列、
Webhook 订阅、AI 用量等）在 `<data-dir>/system.db`。

## APP

一个 APP 是一个目录：`manifest.json` + 静态前端（`dist/`
构建产物，或 `"static": true` 时目录本身即 web 根）+ 可选
`functions/*.js` 后端函数。daemon 托管它并注入
`window.__JM_APP__ = {appId, project, token, permissions,
requireAuth}`，前端用 SDK 或直接 fetch 调数据 API。

APP 来源：内置（仓库 `apps/`）、本地目录/zip 导入、精选商店、
URL/GitHub 安装、AI 生成、MCP 提交。来源由 daemon 按实际
渠道盖章，包内自标不被信任。用户 APP 装在
`<data-dir>/apps/<id>/`，改版自动备份旧版可回滚，数据与
代码分离、更新不动数据。

每个 APP 默认独立 origin（`<app_id>.localhost:<port>` 或
`<app_id>.<你的域名>`），跨 APP 读不到彼此的令牌；
`--single-domain` 时退化为同源 `/apps/<id>/`。

## 权限

APP 在 manifest `permissions` 里声明需要的能力，用户安装时
批准；**有效权限 = 已批准 ∩ 当前声明**，daemon 每次调用
复检。更新新增的权限保持待批准，旧批准继续有效。内置 APP
声明即批准。未知权限名在导入时直接拒绝，防拼写错误变静默
授权。

| 权限 | 作用 |
|---|---|
| `data.kv` | KV 读写 |
| `data.collections` | 文档 collections（含查询/搜索/Realtime 文档事件） |
| `files` | 文件上传/下载/删除 |
| `ai.chat` | AI 网关（非默认 profile 另需 manifest `ai_profiles` 列名） |
| `functions` | 启用 `functions/*.js` 后端路由（函数内能力仍各查权限） |
| `tasks` | 任务 API + manifest 定时任务同步/运行 |
| `data.backup` | 项目备份/恢复/导入/定时备份/WebDAV |
| `webhooks` | Webhook 订阅/触发/投递记录 |
| `mail.send` | 经 daemon SMTP 发信 |

旧名自动归一：`kv`→`data.kv`、`collections`→`data.collections`、
`ai`→`ai.chat`。AI 生成/MCP 提交的 APP 只能声明
`data.kv`/`data.collections`/`files`/`ai.chat`，永远拿不到
代码执行类权限。

## 令牌模型

五种凭证，各管一层：

| 凭证 | 形态 | 用途 |
|---|---|---|
| 主令牌 | `jm_master_…`，存 `<data-dir>/master-token`（0600） | 全权限：Console 登录、管理 API、脚本。**等同 root，勿外泄** |
| APP 能力令牌 | `jm_app_…`，由主令牌+app id+已批准权限集派生 | 注入 APP 页面；只能访问自己 project、只能用已批准权限。批准集变化即轮换 |
| API key | `jm_key_…`，绑定 project+scope，明文只显示一次 | 服务端调用；绕过 `require_auth`，不绕 project/scope 检查；可过期/撤销 |
| 用户 session | `jm_sess_…`，HttpOnly cookie 或 `X-JM-User-Session` 头 | 终端用户登录态，7 天，可撤销 |
| Console session | `jm_console` cookie + CSRF token | 管理后台登录态，7 天 |

传递方式：`Authorization: Bearer <token>`；文件下载、
EventSource 等不方便带头的场景可用 `?token=`。

`require_auth`（manifest 声明或 Console 按 project 开关，
Console 优先）：开启后，APP 令牌调数据 API 还必须带有效
用户 session，否则 `401 code:auth_required`。主令牌与
API key 绕过这一层。本地底座默认关（不打扰），独立部署
对外服务时打开。

## 数据目录布局

```
<data-dir>/
  master-token          # 主令牌，0600
  ai.json               # AI 网关配置（含密钥，0600）
  ai.example.json       # 首次启动生成的参考
  smtp.json             # SMTP 配置，0600
  webdav-<project>.json # 每 project WebDAV 配置，0600
  system.db             # 系统库：任务/日志/keys/session/队列…
  projects/
    <project>.db        # 每 project 一个 SQLite（+ -wal/-shm）
    <project>-files/    # 附件字节，元数据在 project 库
  apps/<id>/            # 用户导入/AI/MCP/商店安装的 APP
  app-drafts/           # AI 生成未确认草稿
  app-backups/          # APP 改版旧版备份
  backups/<project>/    # 项目快照 .jmbak
```

整机迁移 = 停 daemon 后整目录拷贝。`.jmbak` 项目备份只含
单 project 数据，不含主令牌/AI 配置/APP 本体。

## 通用约定

- 错误体：`{"error":"消息","code":"机器码"?}`。
- 请求体上限：全局 4 MiB；文件上传 32 MiB；备份导入
  512 MiB；函数请求体 1 MiB。
- Host 守卫：只放行 loopback、`*.localhost` 与
  `--allowed-hosts` 配置的域名，防 DNS rebinding。
- CORS 默认关闭（APP 与 daemon 同源）；跨域 SDK 用
  `--cors-origins` 精确白名单，永不允许 credentials。
- 限流：API 按 IP/project/凭证三维度，默认各 3000/分钟，
  超限 429 带 `Retry-After`。
