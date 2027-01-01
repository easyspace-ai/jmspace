# 快速开始

## 本地运行（开发）

只需要 Rust 工具链，不需要 CEF/bun（daemon 不依赖浏览器外壳）：

```sh
cargo run -p jm-daemon -- --addr 127.0.0.1:8787 --apps-dir apps
curl http://127.0.0.1:8787/health
# {"status":"ok","version":"0.2.0","protocol":1}
```

release 构建：`cargo build --release -p jm-daemon`，
产物 `target/release/jm-daemon`，拷到任何机器直接跑。

内置多维表格是 Vite 前端，首次需构建（笔记/待办是零构建
单文件 APP，不用）：

```sh
cd apps/bitable && bun install && bun run build
```

启动后：

- 管理后台：<http://127.0.0.1:8787/console>，登录令牌在
  `<data-dir>/master-token`（首次启动生成，0600）。
- 内置 APP：`http://notes.localhost:8787/`、
  `http://bitable.localhost:8787/`、`http://todo.localhost:8787/`
  （每 APP 独立 origin，Chromium 系浏览器会把 `*.localhost`
  解析到回环）。
- APP 注册表：`GET /api/apps`。

数据目录默认每用户目录：macOS
`~/Library/Application Support/jmspace`、Windows
`%APPDATA%\jmspace`、Linux `$XDG_DATA_HOME/jmspace` 或
`~/.local/share/jmspace`；`--data-dir` / `JM_DATA_DIR` 覆盖。

## 第一次调 API

主令牌全权限，适合脚本与服务端调用：

```sh
TOKEN=$(cat ~/.local/share/jmspace/master-token)   # 按你的数据目录调整
BASE=http://127.0.0.1:8787

# KV 写读
curl -X PUT $BASE/api/projects/demo/kv/greeting \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"value":"你好"}'
curl $BASE/api/projects/demo/kv/greeting -H "Authorization: Bearer $TOKEN"

# 文档 collections
curl -X POST $BASE/api/projects/demo/collections/customers \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"张三","city":"上海","amount":120}'
curl "$BASE/api/projects/demo/collections/customers?limit=10" \
  -H "Authorization: Bearer $TOKEN"
```

`demo` 不需要预先创建：project 是逻辑命名空间，首次写入自动
建 `<data-dir>/projects/demo.db`。project id 规则：1–64 字符，
ASCII 字母数字/`-`/`_`。

APP 内开发请用 SDK（自动带能力令牌），见
[APP 开发指南](app-dev.md) 与 [SDK 说明](../../packages/sdk/README.md)。

## 服务器部署

最小形态：daemon 只听回环，前面放反向代理做 TLS。

```sh
jm-daemon --addr 127.0.0.1:8787 \
  --data-dir /var/lib/jmspace \
  --apps-dir /opt/jmspace/apps \
  --allowed-hosts base.example.com \
  --public-url https://base.example.com
```

- `--allowed-hosts` 必填：Host 守卫默认只放行 loopback 与
  `*.localhost`，域名访问不配会 403。
- 每 APP 独立 origin 需要通配 DNS + 通配证书
  （`*.base.example.com`）；没有通配条件时加 `--single-domain`，
  APP 改走 `/apps/<id>/` 同源路径——注意同源时 APP 页能读到
  彼此注入的令牌，**只适合部署自己信任的 APP**。
- systemd unit 与 Caddy/Nginx 示例见
  [部署与运维](deploy-ops.md) 与 [deploy-daemon.md](../deploy-daemon.md)。

多维表格脱离浏览器单独部署就是这个形态：daemon 托管
`apps/bitable/dist`，普通浏览器打开
`https://bitable.base.example.com/`（或单域
`https://base.example.com/apps/bitable/`）。要加登录门，
在 Console「用户」页给 bitable project 打开 `require_auth`
并创建首个 admin，见 [Console 指南](console.md)。

## Docker

```sh
(cd apps/bitable && bun install && bun run build)   # 先产 dist
docker build -f deploy/Dockerfile.daemon -t jm-daemon .
docker run -d --name jm-daemon -p 8787:8787 \
  -v jmspace-data:/data \
  jm-daemon --allowed-hosts base.example.com \
            --public-url https://base.example.com
```

镜像内含 `jm-daemon` + `jm-mcp` 与内置 APP，数据在 `/data`
卷。额外 flag 直接追加在镜像名后。

## 配置速查

flag 覆盖环境变量，环境变量覆盖默认值：

| Flag | 环境变量 | 默认 |
|---|---|---|
| `--addr` | `JM_DAEMON_ADDR` | `127.0.0.1:8787` |
| `--data-dir` | `JM_DATA_DIR` | 每用户目录 |
| `--apps-dir` | `JM_APPS_DIR` | `apps`（相对 CWD） |
| `--allowed-hosts a,b` | `JM_ALLOWED_HOSTS` | 仅 loopback |
| `--single-domain` | `JM_SINGLE_DOMAIN=1` | 关 |
| `--public-url` | `JM_PUBLIC_URL` | 无 |
| `--cors-origins a,b` | `JM_CORS_ORIGINS` | 无 CORS 头 |
| `--no-auth` | —（无 env） | 鉴权开；**部署环境勿用** |

功能级环境变量（AI/SMTP/WebDAV/限流/时区等）见
[部署与运维](deploy-ops.md#环境变量全表)。
