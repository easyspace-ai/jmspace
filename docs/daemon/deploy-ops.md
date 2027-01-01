# 部署与运维

部署形态细节（origin 取舍、反代示例）见
[deploy-daemon.md](../deploy-daemon.md)，本文是运维面汇总。

## 部署清单

1. daemon 只听回环或内网，反向代理做 TLS 与对外入口；
   `--allowed-hosts` 写对外域名，`--public-url` 写对外
   基础 URL（生成入口链接、邮件链接域名）。
2. 每 APP 独立 origin 需通配 DNS + 通配证书；否则
   `--single-domain`（同源令牌风险，只部署可信 APP）。
3. 反代透传 `Host` 与 `X-Forwarded-Proto`（session cookie
   的 Secure 标记靠它）；限流要按真实 IP 时设
   `JM_TRUST_PROXY=1`（仅当反代可信时）。
4. systemd：用仓库 `deploy/jm-daemon.service` 改域名路径，
   自建 `jmspace` 用户与 `/var/lib/jmspace`；或 Docker
   （见[快速开始](quickstart.md#docker)）。
5. 上线前在 Console 给对外 project 打开 `require_auth`、
   建首个 admin、注册策略收紧；确认 `--no-auth` 没开。

## 备份与恢复

三层，按粒度选：

- **项目快照**（日常）：Console/API 建 `.jmbak`，定时备份
  + 保留份数；可下载异地存，或 WebDAV 同步到远端。
  恢复前自动建 pre-restore 快照。建议定期做一次恢复演练：
  把包 import 到测试 project 并恢复验证。
- **整机备份**：停 daemon（或用文件系统快照）后整目录拷贝
  数据目录，含主令牌与全部配置。
- **APP 本体**：用户 APP 在 `<data-dir>/apps/`，随整机
  备份走；内置 APP 随程序发布。

## 日志

- 统一日志在 Console「日志」页或 `GET /api/logs` 查询，
  环形保留 `JM_LOG_MAX_ROWS`（默认 50000，最小 100），
  脱敏不记令牌/请求体。
- 进程日志走 stdout/stderr：systemd 下 `journalctl -u
  jm-daemon`；函数 `base.log` 同时进统一日志与任务运行记录。
- 排查顺序：`/health` → Console 总览 → 日志按
  `level=error` 过滤 → 对应 project 的任务运行记录。

## 限流与限额

| 项 | 默认 | 调整 |
|---|---|---|
| API 限流（IP/project/凭证三维度） | 各 3000/分钟 | `JM_RATE_LIMIT_*_PER_MIN`，0=关该维度 |
| 请求体 | 全局 4 MiB；文件上传 32 MiB；备份导入 512 MiB；函数 1 MiB | 不可调 |
| 函数执行 | 5s、内存 64 MiB、栈 512 KiB | `JM_FN_TIMEOUT_MS`（100–60000） |
| 任务并发 | 4 | `JM_MAX_CONCURRENT_JOBS`（1–64） |
| 邮件 | 每 project 60 封/小时（已发送计） | 不可调 |
| 登录失败 | auth 10 次/5 分钟、Console 10 次/5 分钟/IP | 不可调 |
| Realtime 回放环 | 2048 事件（内存） | 不可调 |

安全响应头默认全开（nosniff、Referrer-Policy、
Permissions-Policy、X-Frame-Options、APP 页 CSP）；
CORS 默认关，跨域用 `--cors-origins` 精确白名单。

## 安全清单

- [ ] 主令牌文件 0600、不进 git、不发聊天；泄露即全权，
      轮换 = 停 daemon、删 `master-token`、重启生成新令牌
      （APP 能力令牌随之全部轮换，页面刷新即得新令牌；
      Console session 需重新登录）。
- [ ] `ai.json`/`smtp.json`/`webdav-*.json` 保持 0600
      （daemon 对过宽权限会打警告）。
- [ ] 对外 project 开 `require_auth`；注册策略默认 open
      只适合内网/试用，公网改 invite/closed。
- [ ] API key 按最小 scope 发、设过期、不用即撤销。
- [ ] MCP 开关默认关；打开后写操作仍逐项批准，不要
      批量无脑批准。
- [ ] APP 权限批准前看清单：`functions`/`tasks`/`webhooks`/
      `mail.send` 是高权限，`fetch_hosts` 是出站白名单。
- [ ] 定期备份 + 恢复演练；数据目录纳入整机备份。

## 环境变量全表

核心参数见[快速开始](quickstart.md#配置速查)。功能级：

| 变量 | 说明 |
|---|---|
| `JM_AI_BASE_URL` / `JM_AI_MODEL` / `JM_AI_API_KEY` / `JM_AI_TIMEOUT_SECS` | AI 默认 profile（覆盖 ai.json；旧名 `AI_*` 亦可；超时默认 60、钳 5–600） |
| `JM_SMTP_HOST/PORT/SECURITY/USERNAME/PASSWORD/FROM` | SMTP（覆盖 smtp.json；security `none\|starttls\|tls`） |
| `JM_WEBDAV_URL/USERNAME/PASSWORD/DIR` | WebDAV 备份（覆盖配置文件） |
| `JM_RATE_LIMIT_IP_PER_MIN` 等三项 | 限流预算，0=关 |
| `JM_TRUST_PROXY=1` | 信 `X-Forwarded-For` 首个 IP |
| `JM_TIMEZONE` | cron 默认时区（IANA 名） |
| `JM_MAX_CONCURRENT_JOBS` | 任务并发，默认 4 |
| `JM_FN_TIMEOUT_MS` | 函数执行截止，默认 5000 |
| `JM_LOG_MAX_ROWS` | 日志保留行数，默认 50000 |
| `JM_WEBHOOK_RETRY_BASE_MS` | Webhook 重试基数，默认 1000 |
| `JM_DB_POOL_MAX` | project DB 连接池，默认 8（1–32） |
| `JM_STORE_ALLOW_INSECURE=1` | 商店 URL 安装允许 http/私网（开发逃生口，默认关） |

## 升级与回滚

升级 = 换二进制重启（数据目录不动，schema 迁移自动）。
回滚 = 换回旧二进制；升级前建议先做整机备份或至少
关键 project 快照。APP 更新走商店/导入漏斗，旧版自动
备份，可在 Console 或 API 回滚。

## 故障排查

- **403 host not allowed**：`--allowed-hosts` 没配对外域名，
  或反代没透传 Host。
- **APP 页空白/未构建**：bitable 需 `bun run build` 产
  `dist/`；注册表 `GET /api/apps` 看 `built` 字段。
- **401 auth_required**：project 开了 `require_auth`，
  APP 令牌之外还要用户登录 session。
- **AI 503**：模型未配置，Console「AI」页配置并测试连接。
- **邮件发不出**：Console「消息」页查 SMTP 配置与邮件
  日志；未配置时验证/找回邮件降级（不拦登录，除非
  verify_policy=required 且 SMTP 已配置）。
- **端口占用/起不来**：看启动行打印的 addr/data-dir；
  `--addr` 换端口。数据目录权限须归运行用户。
- **磁盘满**：查 `backups/` 与 `projects/*-files/`；
  备份保留份数、孤儿附件清理（API orphan-scan/cleanup）。
