# 安全审计报告（2027-01-01，夜间第 25 刀）

范围：jm-daemon 全部 HTTP 面（数据 API / Console / APP 托管 /
functions / AI 网关 / MCP / 商店 / WebDAV / OAuth）+ 依赖。
方法：逐项代码复核 + `cargo deny check advisories` +
`scripts/verify_security.py` 回归断言（新增）。

## 发现与修复

### 高
1. **依赖漏洞（已修）**：`cargo deny` 报 2 个漏洞 +
   2 个 unmaintained。
   - RUSTSEC-2026-0709：rquickjs-sys 0.11 内置 quickjs-ng
     快照含已知 UAF（在野利用，JS 沙箱逃逸 = 宿主 RCE）。
     升 rquickjs 0.11 → 0.15（loader 签名适配）。
   - RUSTSEC-2026-0459：libsqlite3-sys 经 C SQLite
     CVE-2026-119375。升 rusqlite 0.37 → 0.44
     （libsqlite3-sys 0.35 → 0.41）。
   - RUSTSEC-2026-0543/0555：chrono / chrono-tz
     unmaintained。用 jiff 替换 chrono+chrono-tz+
     iana-time-zone（cron 时区/DST 语义由既有
     `cron_timezone`/`cron_dst` 测试守住）。
   - 修复后 `cargo deny check advisories` = ok。
     （本机无 cargo-audit，cargo-deny 等价覆盖 RustSec 库。）
2. **静态托管路径穿越绕过（已修）**：
   `/apps/<app>/../<app>/functions/secret.js` 及
   `./functions/`、`functions//` 形式可绕过
   manifest/functions 源码保护（canonicalize 后仍在
   web root 内，旧检查只比对原始字符串）。
   修：含 `..` 段直接 404；路径先归一化（去空段/`.`、
   反斜杠同等对待）再做大小写不敏感的
   manifest/functions 检查；canonicalize+前缀仍是硬边界。

### 中
3. **无限流（已修）**：此前只有登录/注册/邮件的专项限速，
   数据 API 可被无限刷。新增 `security.rs` 中间件：
   IP / project / 凭证指纹（令牌哈希，不存明文）三维度
   固定窗口限流（默认各 3000/分钟，
   `JM_RATE_LIMIT_{IP,PROJECT,CREDENTIAL}_PER_MIN` 可调，
   0 关闭），超限 429 + `Retry-After` + 审计日志
   （新来源 `security`）。`X-Forwarded-For` 仅
   `JM_TRUST_PROXY=1` 时采信，防伪造绕 IP 预算。
4. **安全响应头缺失（已修）**：此前只有 Console 与
   AI/MCP APP 有 CSP。现所有响应带
   `X-Content-Type-Options: nosniff`、
   `Referrer-Policy: no-referrer`、
   `Permissions-Policy`（camera/mic/geo/payment 关）、
   `X-Frame-Options`（Console/auth DENY，其余
   SAMEORIGIN）；无 CSP 的 HTML（内置/用户 APP）补
   同源 CSP（`connect-src 'self'` 防令牌外带；
   保留 inline 与 Google Fonts，bitable 依赖）。
   Console 与 AI/MCP 的更严 CSP 不被覆盖。
5. **请求体上限不全（已修）**：此前靠 axum Json 默认
   2MiB、个别路由自设。现全局 `DefaultBodyLimit` 4MiB，
   文件上传路由 32MiB，备份导入保持 512MiB 路由上限；
   functions 仍 1MiB。超限 413（脚本断言）。
6. **文件 id 路径校验弱（已修）**：旧检查只挡 `/` 与
   `..`，Windows 下 `C:\...` 绝对路径 join 可逃逸。
   新增 `valid_file_id` 单段字符集校验，覆盖数据 API
   与 Console 的下载/删除/孤儿清理。
7. **出站响应体无上限（已修）**：OAuth token/userinfo、
   AI 网关上游 `read_to_string` 无 cap，恶意/故障上游
   可撑爆内存。分别封 1MiB / 8MiB（webhook、fetch、
   crawl、商店下载此前已有 cap）。

### 低
8. **令牌比较（已修）**：`token_eq` 原先长度不同直接
   返回（长度时序泄漏）；改 SHA-256 摘要定长折叠比较。
   OAuth state 的 `!=` 改走 `token_eq`。其余密钥比较
   复核：CSRF/主令牌/APP 令牌均走 `token_eq`；
   session/API key/邀请码只存哈希、按哈希查库；
   bitable inbound token 在 JS 函数内字符串比较
   （QuickJS 内，风险低，记录在案）。
9. **审计日志缺口（已修）**：APP 本地导入/商店安装/
   批准权限/卸载/生成 APP 安装/回滚/AI 配置变更此前
   只有 http 请求日志。现均写统一日志（来源 `app`/
   `console`，含 app id/权限集/是否删数据，不记密钥）。
   既有覆盖复核：auth、console 登录、backup、apikey、
   MCP、webhook/mail、webdav、fork、任务、函数均有记录。

## 复核无问题（记录）
- **CORS**：默认无任何 `Access-Control-*`（APP 与 daemon
  同源）。新增配置化白名单 `--cors-origins` /
  `JM_CORS_ORIGINS`（精确 origin、预检仅白名单、
  永不允许 credentials），供独立 SDK 跨域使用。
- **SSRF**：webhook / functions `base.fetch` / crawl /
  商店下载均走 jm-headless `validate_outbound_url`
  （http(s)、无 URL 凭证、解析地址逐个验私网/环回/
  link-local/元数据、重定向逐跳复检或不跟随）。
  WebDAV 允许私网是设计（管理员自配 NAS，文档注明）；
  OAuth 自定义 issuer 限 https 或 loopback，端点为
  管理员配置；AI base_url 为管理员配置（本地 Ollama
  场景）。残留 resolve-then-connect TOCTOU 已在
  jm-headless 文档注明（ureq 不能按预校验 IP 连接）。
- **路径穿越**：zip 导入/备份导入逐条目校验
  （绝对路径/`..`/非 Normal 组件拒绝、总量上限）；
  functions 模块 loader canonicalize 限定 functions/；
  project/app/draft/backup id 均有格式校验；
  install 目录 staging 有文件数/总量预算。
- **鉴权模型**：主令牌 0600、APP 令牌绑定
  project+批准权限集且每次复检、Host 校验防
  rebinding、Console session HttpOnly+SameSite=Strict
  +CSRF+登录限速、用户密码 argon2id、session 哈希存储。

## 残留风险（未在本刀解决）
- 单域模式 APP 同源，token 可被同源其他 APP 读取
  （部署文档已警告，只部署可信 APP）。
- APP 令牌注入 index 页：能打开 APP 页者可取该 APP
  能力令牌（本地模型可接受；服务器靠 require_auth/
  API key 收口）。
- JS functions 与 daemon 同进程（QuickJS 沙箱）：
  引擎漏洞即宿主风险——靠依赖及时升级（本刀即例），
  进程隔离是后续架构项。
- 无 TLS 终止（靠反向代理，部署文档已写）；
  限流为单机内存窗口（多实例部署需代理层限流）。

## 验证
- `cargo build/test --workspace` 零警告，87 tests。
- `scripts/verify_security.py` 全过（安全头/CSP/CORS
  白名单与预检/413 与路由上限/穿越四式+静态六式/
  审计日志/三维度 429+Retry-After）。
- 回归抽样：verify_fn_modules（rquickjs 0.15）、
  verify_apikeys、verify_console_standalone、
  verify_logs 均 exit 0。
