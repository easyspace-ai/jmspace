# jm-daemon 独立部署（服务器模式）

jm-daemon 是独立 BaaS：一个二进制 + 数据目录 + APP 目录，不需要
jmspace 浏览器外壳。多维表格等 APP 随 daemon 一起部署，用普通浏览器
打开即可；管理走 daemon 自带的 `/console`。

## 两种 origin 形态（先选这个）

每个 APP 的能力令牌注入在其 index 页面里，所以 APP 之间必须 origin
隔离，否则一个 APP 能读另一个 APP 页面里的令牌。

| 形态 | 地址 | 前提 | 取舍 |
|---|---|---|---|
| 每 APP 子域名（默认，推荐） | `https://bitable.base.example.com/`、`https://notes.base.example.com/` | 通配 DNS `*.base.example.com` + 通配 TLS 证书 | APP 间 origin 隔离，令牌互不可读；本地 `*.localhost` 浏览器自动解析到回环 |
| 单域回退 `--single-domain` | `https://base.example.com/apps/bitable/` | 无通配 DNS 时用 | **所有 APP 同源**：任一 APP 的 JS 能 fetch 其他 APP 的 index 读出其令牌、共享 localStorage。只适合只部署自己信任的 APP（如只跑多维表格一个）的场景；不要在单域模式下装 AI 生成/第三方 APP |

## 配置

```sh
jm-daemon \
  --addr 127.0.0.1:8787 \
  --data-dir /var/lib/jmspace \
  --apps-dir /opt/jmspace/apps \
  --allowed-hosts base.example.com \
  --public-url https://base.example.com
# 单域回退再加： --single-domain
```

- `--addr`：监听地址。经反向代理时绑回环即可；直连公网才绑 `0.0.0.0:8787`
  （不推荐，务必套 TLS 代理）。
- `--allowed-hosts`：允许的 Host（防 DNS rebinding）。填你的域名；
  子域名形态下 `*.base.example.com` 的 APP 子域会自动放行
  （`app_host_label` 匹配），apex 域名本身要写进来。
- `--public-url`：对外基础 URL，生成 APP 入口链接用（代理后 Host
  不可靠时靠它）。子域名形态下入口为 `https://<app>.base.example.com/`。
- 环境变量等价物：`JM_DAEMON_ADDR / JM_DATA_DIR / JM_APPS_DIR /
  JM_ALLOWED_HOSTS / JM_SINGLE_DOMAIN=1 / JM_PUBLIC_URL`。
- AI 网关：`JM_AI_BASE_URL / JM_AI_MODEL / JM_AI_API_KEY` 或数据目录
  `ai.json`（0600），也可在 Console 里填。
- `--no-auth` 只限本地开发，服务器上绝不要开。

主令牌首次启动生成在 `<data-dir>/master-token`（0600）。Console 登录
用它；不要把它发给 APP 或前端代码，服务端脚本也不要用它——用
API Keys（下节），主令牌只作 break-glass。

## API Keys（服务端调用）

Console →「API Keys」页按 project 创建：名称 + scope 权限子集
（`data.kv`/`data.collections`/`files`/`functions`/`ai.chat`/
`tasks`/`data.backup`）+ 可选过期。明文 `jm_key_…` 只显示一次，
库里只存哈希；列表只见前缀与末四位。调用方带
`Authorization: Bearer jm_key_…` 即可调该 project 的数据/函数/AI
接口（SDK 服务端用法见 `packages/sdk` 头注释）。语义：

- 不能越 project（403）、不能超 scope（403）；撤销/过期即时 401。
- API key 是机器凭证，**旁路**该 project 的 `require_auth` 用户门
  （服务端没有人类 session），但只在 scope 内——按最小权限发放、
  设过期、泄露立即在 Console 撤销。
- 不能管理密钥/APP/Console/MCP（仍需主令牌或 Console session）。
- 创建/撤销/使用/拒绝都进统一日志（来源 `apikey`，不记明文）。

## 用户认证（多人使用时开启）

默认关闭：APP 只凭能力令牌访问数据（本地底座形态）。部署到服务器给
多人用时，按 project 开启终端用户认证，两种方式任选其一（Console
设置优先于 manifest）：

1. Console →「用户」页选 project → 开启「需要登录（require_auth）」；
2. APP 的 `manifest.json` 写 `"require_auth": true`。

开启后该 project 的数据/函数/AI 接口除 APP 令牌外还须带有效用户
session（daemon 下发的 HttpOnly cookie，SDK 客户端用
`X-JM-User-Session` 头），未登录返回 401 `auth_required`，多维表格
会自动弹登录/注册表单。用户库在各 project 自己的 SQLite 里，互不
相通；密码 argon2id 哈希，session 只存哈希、7 天过期、可撤销。

首个 admin 的创建：project 的**第一个用户自动成为 admin**——可以
在 Console「用户」页直接创建（推荐，部署后第一件事），也可以让
第一个人在 APP 里注册。之后注册的用户都是 member，Console 里可
提升/降级、禁用（立即撤销其全部 session）、重置密码。最后一个
admin 不能被降级或禁用，防止锁死。注意：开启 require_auth 前先
建好 admin 并验证能登录，再对外开放；主令牌与 Console 不受
require_auth 影响（管理通道始终可用）。

注册与邮箱验证策略（Console「用户」页按 project 设置）：

- **注册策略**：开放 / 邀请码（Console 生成邀请码，明文只显示
  一次，可限次数与有效期、可撤销）/ 关闭（只能管理员建号）。
  project 无用户时首个注册不受策略限制（防锁死）。
- **邮箱验证**：不验证 / 可选（未验证可登录，账号标记未验证）/
  必须（未验证禁止登录）。验证与找回密码邮件走 SMTP 管线
  （Console「消息」页配置）；链接 token 只存哈希、一次性、
  验证 24 小时 / 重置 1 小时过期，重置后全部 session 失效。
  邮件链接域名取 `--public-url`，未设置时用请求 Host——对外
  部署建议设置 public-url。

OAuth 登录（GitHub / Google / 自定义 OIDC，Console「用户」页底部按
project 配置）：在 provider 处创建 OAuth App，回调地址填 Console
里显示的 `https://<你的域名>/api/projects/<project>/auth/oauth/<provider>/callback`，
把 client_id / client_secret 填回 Console 并启用——secret 只存
daemon、永不回显，留空保存保留旧值。自定义 provider 填 issuer
走 OIDC discovery，或逐项填 authorize/token/userinfo 端点（须
https，本地开发可用 http://127.0.0.1）。流程为授权码 + PKCE，
state 单次使用且绑定浏览器 cookie。账号绑定策略：已知身份直接
登录；同邮箱已有账号时，**仅当 provider 已验证邮箱且本地账号
邮箱已验证才自动合并**，否则拒绝并说明原因（不静默合并、不建
重复账号）；新邮箱按注册策略建号（关闭/邀请码时 OAuth 不能建
新号）。未配置或未启用的 provider 不会在 APP 登录门出现按钮。
- **无 SMTP 时明确降级**：验证/重置邮件发不出，「必须验证」
  自动降级为可选（不会锁死所有人），登录门会提示联系管理员；
  管理员在 Console「用户」页可手动验证、重置密码。首个用户与
  Console 创建的用户天生已验证。

## 反向代理（Caddy 示例，自动通配证书需 DNS 验证）

```caddyfile
base.example.com, *.base.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

Nginx 同理：`server_name base.example.com *.base.example.com;` +
`proxy_pass http://127.0.0.1:8787;`，并透传 `Host` 与
`X-Forwarded-Proto`（Console session cookie 的 Secure 标记靠它）。

## systemd

`deploy/jm-daemon.service` 有现成 unit，改路径后：

```sh
sudo cp deploy/jm-daemon.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now jm-daemon
journalctl -u jm-daemon -f
```

## Docker

`deploy/Dockerfile.daemon` 构建只含 daemon + 内置 APP 的镜像
（多维表格需先 `bun run build` 产出 dist，见文件内注释）：

```sh
docker build -f deploy/Dockerfile.daemon -t jm-daemon .
docker run -d --name jm-daemon -p 127.0.0.1:8787:8787 \
  -v jm-data:/data \
  -e JM_ALLOWED_HOSTS=base.example.com \
  -e JM_PUBLIC_URL=https://base.example.com \
  jm-daemon
```

## 数据与备份

数据全在 `--data-dir`：每 project 一个 SQLite
（`projects/<id>.db`）+ 文件目录（`projects/<id>-files/`）+
`system.db`（任务/审批/MCP/Console session）+ `apps/`（用户/AI APP）+
`master-token` + `ai.json`。

项目级备份走 Console「备份」页或 API：快照是单文件 `.jmbak` 包
（数据库在线快照+附件+SHA256 校验清单，存 `<data-dir>/backups/<project>/`），
可下载导出、上传导入到另一台 daemon；恢复前自动留底当前状态，损坏包
会被校验拒绝。建议在 Console 给每个 project 开定时备份（保留份数轮转
只删定时备份）。整机迁移仍可整目录拷贝/rsync；注意 `.jmbak` 只含单个
project 的数据，不含 `master-token`/`ai.json`/APP 本体，整机灾备请另行
备份整个数据目录。

## 上线检查

1. `curl https://base.example.com/health` 返回 ok。
2. 浏览器开 `https://base.example.com/console`，用 master-token 登录，
   总览能看到 APP 与项目。
3. 打开多维表格入口，建表录入，刷新数据还在。
4. 未登录访问 `/api/console/overview` 应 401；APP 页面里拿不到主令牌。
5. 确认没有 `--no-auth`、数据目录权限 0700、master-token 0600。
6. 多人使用：Console「用户」页建首个 admin、开启 require_auth，
   无痕窗口打开 APP 应弹登录门，未登录调数据 API 应 401。
