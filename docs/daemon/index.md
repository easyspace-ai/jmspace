# jm-daemon 文档

jm-daemon 是 jmspace 的 BaaS 后端：一个独立的 Rust 二进制，
自带数据（KV / 文档 collections / 文件）、终端用户认证、JS
后端函数、定时任务、Realtime、AI 网关、备份、Webhook/邮件、
APP 托管与管理后台 Console。它可以集成在 jmspace 浏览器底座里
运行，也可以完全脱离浏览器、单独部署到服务器上，用普通浏览器
访问它托管的 APP（例如多维表格）。

定位一句话：**Appwrite 的功能面、PocketBase 的体重**——单二进制
+ 每 project 一个 SQLite 文件，再加本地任务引擎与 Agent/MCP 接入。

## 文档导航

| 文档 | 内容 |
|---|---|
| [快速开始](quickstart.md) | 本地运行、服务器部署、Docker、第一次调 API |
| [核心概念](concepts.md) | project / APP / 权限 / 令牌模型 / 数据目录 |
| [API 参考](api-reference.md) | 全部 HTTP 端点、请求/响应、curl 示例 |
| [Console 指南](console.md) | 管理后台各模块用法 |
| [部署与运维](deploy-ops.md) | 反向代理、备份、日志、限流、安全清单、故障排查 |
| [APP 开发指南](app-dev.md) | manifest 全表、权限表、后端函数、上架商店 |
| [FAQ](faq.md) | 常见问题与已知限制 |

仓库内另有：[部署细节](../deploy-daemon.md)、
[BaaS 功能对照与路线图](../daemon-baas-roadmap.md)、
[安全审计](../security-audit-2027-01-01.md)、
[性能报告](../perf-2027-01-01.md)、
[SDK 说明](../../packages/sdk/README.md)。

## 能力总览

- **数据**：KV、文档 collections（字段查询 + FTS5 全文搜索）、
  文件存储、孤儿附件清理；每 project 独立 SQLite，物理隔离。
- **认证**：每 project 独立终端用户（邮箱密码 Argon2id、邮箱
  验证、找回密码、邀请码、GitHub/Google/自定义 OIDC 登录）、
  `require_auth` 数据门、API Keys。
- **后端扩展**：QuickJS 沙箱 JS 自定义路由/函数（共享模块、
  流式 fetch）、cron/间隔定时任务、爬虫任务、失败重试。
- **实时与消息**：SSE Realtime 变更流、出站 Webhook（HMAC
  签名+重试）、SMTP 邮件发送。
- **AI**：OpenAI 兼容网关（多 profile、流式、用量统计），
  密钥只存 daemon；AI 实时生成 APP。
- **APP 平台**：静态 APP 托管（每 APP 独立 origin）、安装/
  权限审批/卸载/回滚、精选商店 + URL/GitHub 安装。
- **Agent 接入**：MCP（外部 AI 提交 APP/读写数据/建任务，
  写操作待批准）、数据分叉 fork/merge/undo 审查。
- **运维**：项目快照备份/恢复/导入导出/定时/WebDAV 同步、
  统一日志、限流、CORS 白名单、安全响应头。

明确不做：多租户计费、移动端 SDK、Postgres 兼容。
