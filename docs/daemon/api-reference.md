# API 参考

基址为 daemon 地址，下例 `$BASE=http://127.0.0.1:8787`，
`$TOKEN` 为主令牌（APP 内用注入的能力令牌，服务端可用
API key）。鉴权模型见[核心概念](concepts.md#令牌模型)。
错误体统一 `{"error":"...","code":"..."?}`。

鉴权分组速览：

- **公开**（仍受 Host 守卫）：`GET /health`、`GET /api/apps`、
  APP 静态托管、`GET /console`、验证/重置落地页。
- **数据 API**（`/api/projects/{p}/…`）：主令牌 / API key
  （scope 匹配）/ APP 令牌（同 project + 已批准权限）；
  `require_auth` project 上 APP 令牌另需用户 session。
- **Auth API**：主令牌或同 project APP 令牌（不要求具体
  权限）；verify、password-reset/confirm、OAuth start/callback
  为公开例外。
- **管理 API**（APP 生成/导入/商店/MCP/forks/API keys/日志/
  master 备份）：仅主令牌。
- **Console API**（`/api/console/…`）：Console session cookie，
  写操作另需 `X-CSRF-Token` 头。

## 健康与注册表

```sh
curl $BASE/health
# {"status":"ok","version":"0.2.0","protocol":1}
curl $BASE/api/apps        # {"apps":[AppInfo...]}，含批准状态与入口 URL
```

## KV（权限 `data.kv`）

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/projects/{p}/kv?limit=&offset=` | key 列表（按 key 排序；limit 1–10000，缺省全量） |
| GET | `/api/projects/{p}/kv/{key}` | `{project,key,value}`，缺失 404 |
| PUT | `/api/projects/{p}/kv/{key}` | 体 `{"value":<任意JSON>}`，upsert |
| DELETE | `/api/projects/{p}/kv/{key}` | 204，缺失 404 |

## Collections 文档（权限 `data.collections`）

集合名规则同 project id。文档 id `query`/`search` 为保留字。

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/projects/{p}/collections/{c}?limit=&offset=` | 文档列表（`updated_at,id` 排序） |
| POST | `/api/projects/{p}/collections/{c}` | 体即文档；id 取 `document.id` 否则生成；upsert，201 |
| GET | `/api/projects/{p}/collections/{c}/{id}` | 单文档 |
| PUT | `/api/projects/{p}/collections/{c}/{id}` | 体即文档，upsert |
| DELETE | `/api/projects/{p}/collections/{c}/{id}` | 204 |

### 字段查询

```sh
curl -X POST $BASE/api/projects/demo/collections/customers/query \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"where":[{"field":"city","op":"eq","value":"上海"},
                {"field":"amount","op":"gte","value":100}],
       "orderBy":[{"field":"amount","dir":"desc"}],"limit":50}'
# {"project":"demo","collection":"customers","documents":[...],"count":N,"limit":50,"offset":0}
```

- 操作符：`eq ne gt gte lt lte contains in`，多条件 AND；
  比较带类型守卫（数值条件只匹配 number 等）。
- `field` 支持点路径（`addr.city`，≤8 段）与数组下标段。
- `contains`：字符串子串或数组元素成员；`in`：1–100 个标量。
- `limit` 默认 100（1–1000），`count` 为分页前总匹配数；
  where ≤32 条，orderBy ≤4 条，缺失/null 排序恒最后。

### 全文搜索（FTS5）

```sh
curl -X POST $BASE/api/projects/demo/collections/customers/search \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"q":"张三 上海"}'
```

索引文档内所有字符串值（键与数字/布尔不索引），trigram
分词，中文子串可用；多词 AND，≤16 词。响应同 query。

## 文件（权限 `files`）

```sh
# 上传：data 为 data URL 或裸 base64，请求体上限 32 MiB
curl -X POST $BASE/api/projects/demo/files \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"photo.png","data":"data:image/png;base64,iVBOR..."}'
# 201 {"id":"...","name":"photo.png","url":"/api/projects/demo/files/...","size":N,"mime":"image/png"}

curl $BASE/api/projects/demo/files/<id> -H "Authorization: Bearer $TOKEN" -o photo.png
# 或 ?token= 形式给 <img> 用
curl -X DELETE $BASE/api/projects/demo/files/<id> -H "Authorization: Bearer $TOKEN"
```

孤儿附件（id 不出现在任何文档/KV 中）：

- `POST /api/projects/{p}/files/orphan-scan` →
  `{orphans:[{id,filename,size,updatedAt}],totalBytes}`
- `POST /api/projects/{p}/files/orphan-cleanup` 体
  `{"ids":[...]}`，服务端重扫后只删仍孤儿的 →
  `{deleted,freedBytes,ids}`

## 终端用户 Auth

每 project 独立用户库。角色 `admin|member`，project 内
首个用户恒为 admin。密码 8–128 字符，Argon2id 哈希。
Session 7 天，cookie `jm_user_<project>`（HttpOnly）+
响应体 `session_token`（SDK 用 `X-JM-User-Session` 头）。

基址 `/api/projects/{p}/auth`：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/config` | `{require_auth,registration,verify_policy,mail_configured,oauth_providers}` |
| POST | `/register` | `{email,password,invite_code?}` → 201 `{user,project,session_token,expires_at}` |
| POST | `/login` | `{email,password}`；失败统一 401 防枚举；失败限流 429 |
| POST | `/logout` | 吊销 session，恒 200 |
| GET | `/me` | 当前用户，无 session 401 `auth_required` |
| POST | `/password` | `{current_password,new_password}`，成功吊销全部 session |
| POST | `/verify` | 公开；`{token}` 邮箱验证（24h、一次性） |
| POST | `/resend-verification` | `{email}`，统一响应防枚举 |
| POST | `/password-reset/request` | `{email}`，统一响应防枚举 |
| POST | `/password-reset/confirm` | 公开；`{token,new_password}`（1h、一次性） |

注册策略 `open|invite|closed`、邮箱验证策略
`off|optional|required`（required 仅 SMTP 已配置时拦登录），
在 Console「用户」页按 project 配置。落地页：
`GET /auth/verify`、`GET /auth/reset`。

```sh
curl -X POST $BASE/api/projects/demo/auth/register \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"email":"a@example.com","password":"correct-horse-1"}'
```

### OAuth（GitHub / Google / 自定义 OIDC）

- `GET /api/projects/{p}/auth/oauth/{provider}/start?return_to=/path`
  公开浏览器跳转，授权码 + PKCE S256，302 到 provider。
- `GET /api/projects/{p}/auth/oauth/{provider}/callback`
  回调落 daemon，成功设 session cookie 并 302 回 `return_to`
  （仅同站相对路径）。
- Provider 在 Console「用户」页按 project 配置
  （client secret 只存 daemon、永不回显）。回调地址填
  `https://<域名>/api/projects/{p}/auth/oauth/{provider}/callback`。
- 账号合并：同邮箱仅当 provider 与本地账号邮箱都已验证时
  合并，否则拒绝；`invite` 注册策略下 OAuth 新账号被拒
  （先邀请码注册并验证，再 OAuth 合并）。

## Realtime（SSE）

```sh
curl -N "$BASE/api/projects/demo/realtime?collections=customers,kv&token=$TOKEN"
# : connected
# id: 123
# event: change
# data: {"id":123,"kind":"document.updated","project":"demo","collection":"customers","doc_id":"...","document":{...},"ts_ms":...}
```

- 事件 kind：`document.created/updated/deleted`、`kv.set/deleted`、
  `project.restored`。可见性按令牌权限过滤（master 全收；
  API key 按 scope；APP 令牌按已批准权限且受 require_auth）。
- `collections` 逗号过滤；KV 事件需列表含字面量 `kv`。
- 断线补发：`Last-Event-ID` 头或 `?since=`，内存环保留最近
  2048 个事件；窗口已过先发 `event: resync`。15 秒心跳；
  慢消费者队列满即断开，靠重连补发。环为内存态，daemon
  重启丢回放历史。
- 写请求带 `x-jm-client-id` 头时事件回带 `origin`，供回声抑制。
- SDK：`base.realtime.subscribe({collections,onEvent,onResync})`
  自动重连。

## 任务（权限 `tasks`）

```sh
curl -X POST $BASE/api/projects/demo/jobs \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"daily-stats","kind":"function",
       "schedule":{"cron":"0 9 * * *","timezone":"Asia/Shanghai"},
       "params":{"function":"statsSnapshot"},
       "max_retries":2,"retry_backoff_secs":30,"timeout_secs":300}'
```

| 方法 | 路径 | 说明 |
|---|---|---|
| GET/POST | `/api/projects/{p}/jobs` | 列表 / 创建（201） |
| POST | `/api/projects/{p}/jobs/preview` | `{schedule,count}` 预览下次运行 |
| GET/PUT/PATCH/DELETE | `/api/projects/{p}/jobs/{id}` | 查/改/删（manifest 任务仅可改 enabled） |
| POST | `/api/projects/{p}/jobs/{id}/run` | 同步运行，200 回最终运行记录 |
| GET | `/api/projects/{p}/jobs/{id}/runs?limit=` | 运行历史（每 job 保留 100） |
| GET | `/api/jobs` | 主令牌：全部 job + 并发状态 |

- kind：`function`（调 APP 的 `base.schedule` handler，
  `params.function` 指名，`params.payload` 传参）或 `crawl`
  （抓 `params.url` 提取标题/文本/链接/表格写入
  `params.collection`，默认 `crawl_results`；`append:true`
  每跑一条新文档）。crawl 有 SSRF 防护：host 须在 manifest
  `fetch_hosts` 白名单内（job `allowed_hosts` 只能收窄），
  私网默认拒。
- schedule：`cron`（5 段数值 cron，支持 `*`、列表、范围、
  步长；日与周都受限时 OR 语义；`timezone` IANA 名，缺省
  daemon 系统时区）与 `interval_secs`（1–2678400）二选一。
- 错过的运行跳过、永不补跑；job 不与自身重叠；全局并发
  `JM_MAX_CONCURRENT_JOBS` 默认 4。失败重试
  `max_retries` 0–10，退避翻倍封顶 3600s；每次尝试独立
  运行记录。完成发 `task.succeeded/failed` webhook。

## 后端函数（权限 `functions`）

`ANY /api/projects/{p}/fn/{*path}` 分发到 APP
`functions/*.js` 里 `base.route(method, pattern, handler)`
注册的路由（pattern 支持 `:param` 段）。manifest
`public_functions` 前缀在未带任何令牌时公开（handler 须
自鉴权，如 webhook 接收）。

```sh
curl $BASE/api/projects/bitable/fn/stats -H "Authorization: Bearer $TOKEN"
```

沙盒与 `base.*` 能力见 [APP 开发指南](app-dev.md#后端函数)。
无路由匹配 404，方法不符 405，JS 错误 500，超时 504
（默认 5s，`JM_FN_TIMEOUT_MS` 可调）。

## AI 网关（权限 `ai.chat`）

```sh
curl $BASE/api/ai/status -H "Authorization: Bearer $TOKEN"
curl -X POST $BASE/api/ai/chat \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"messages":[{"role":"user","content":"你好"}]}'
# {"content":"...","model":"..."}
curl -N -X POST $BASE/api/ai/chat/stream \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"messages":[{"role":"user","content":"写一首短诗"}]}'
# SSE: event: start / delta* / done（含 usage）/ error
```

- 请求：`messages` 1–64 条（role 仅 system/user/assistant，
  单条 ≤60000 字符、总 ≤120000），`temperature` 默认 0.3
  （0–2），`max_tokens` 默认 1024（1–8192），可选 `profile`
  选命名模型（APP 须 manifest `ai_profiles` 列名；API key
  只能用默认 profile）。
- 未配置模型 503，上游超时 504，上游错误 502；stream 开流
  后错误以 SSE `error` 事件返回。密钥只存 daemon，永不下发。
- 配置：主令牌 `GET|POST /api/ai/config`，或 Console「AI」页，
  或 `<data-dir>/ai.json` / `JM_AI_*` 环境变量（见
  [部署与运维](deploy-ops.md)）。用量（近 7 天）在 Console
  「AI」页查看。

## 备份（权限 `data.backup`）

项目快照 `.jmbak` 单文件包（DB 快照 + 附件 + SHA256 清单，
恢复前全量校验）。三张面同一 handler：数据 API
`/api/projects/{p}/backups/…`、主令牌 `/api/backups/{p}/…`、
Console `/api/console/backups/{p}/…`。

| 方法 | 路径（数据 API 面） | 说明 |
|---|---|---|
| GET | `/api/projects/{p}/backups` | 快照列表 |
| POST | `/api/projects/{p}/backups` | 立即快照 `{label?}`，201 |
| GET | `/api/projects/{p}/backups/{id}/download` | 下载 `.jmbak` |
| POST | `/api/projects/{p}/backups/import` | 体为包原始字节（≤512 MiB），校验后入列表，不恢复 |
| POST | `/api/projects/{p}/backups/{id}/restore` | 恢复（先自动建 pre-restore 快照；发 `project.restored` 事件） |
| DELETE | `/api/projects/{p}/backups/{id}` | 删除快照 |
| GET/PUT | `/api/projects/{p}/backups/schedule` | 定时备份 `{enabled,interval_secs,keep}` |

恢复/删除在 `require_auth` project 上需 admin 用户 session
（主令牌/Console 放行）。定时轮换只剪 scheduled 快照。
主令牌面同形：`/api/backups/{project}`、
`/api/backups/{project}/import`、`/api/backups/{project}/schedule`、
`/api/backups/{project}/{id}`、
`/api/backups/{project}/{id}/download`、
`/api/backups/{project}/{id}/restore`。

WebDAV 同步（仅数据 API 面）：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET/PUT | `/api/projects/{p}/backups/webdav` | 配置 `{url,username,password,dir,interval_secs}`（密码不回显，空=保留） |
| POST | `/api/projects/{p}/backups/webdav/test` | 连通性测试 |
| POST | `/api/projects/{p}/backups/webdav/sync` | 建快照并上传 |
| GET | `/api/projects/{p}/backups/webdav/remote` | 远端包列表 |
| POST | `/api/projects/{p}/backups/webdav/pull` | `{filename}` 拉回本地列表（不恢复） |

## Webhook 与邮件（权限 `webhooks` / `mail.send`）

可订阅事件：`document.created/updated/deleted`、`kv.set/deleted`、
`user.created`、`task.succeeded/failed`，及通配
`document.*`/`kv.*`/`user.*`/`task.*`/`*`。投递 POST 体
`{id,event,project,ts,data}`，头带
`X-JM-Signature: sha256=<HMAC-SHA256(secret, body)>`；
仅 2xx 算成功，至多 5 次尝试、退避重试，重启恢复未投递；
SSRF 防护（私网目标默认拒，Console 可开 `allow_private`）。

| 方法 | 路径 | 说明 |
|---|---|---|
| GET/POST | `/api/projects/{p}/webhooks` | 订阅列表 / 创建 `{url,events,secret?}`（secret 明文只回一次） |
| DELETE | `/api/projects/{p}/webhooks/{id}` | 删除订阅 |
| POST | `/api/projects/{p}/webhooks/{id}/test` | 发测试投递 |
| GET | `/api/projects/{p}/webhooks/deliveries?limit=` | 投递记录 |
| POST | `/api/projects/{p}/webhooks/trigger` | 即席投递 `{url,payload?,event?,secret?}`，等首次尝试结果 |

邮件（SMTP 配置在 Console「消息」页或 `JM_SMTP_*` 环境变量）：

```sh
curl -X POST $BASE/api/projects/demo/mail/send \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"to":"a@example.com","subject":"你好 {{name}}",
       "text":"正文","vars":{"name":"张三"}}'
```

`to` 字符串或数组（1–20 个），`text`/`html` 至少一个，
`{{var}}` 模板替换。未配置 SMTP 503 `mail_not_configured`；
每 project 每小时至多 60 封已发送，超限 429。
`GET /api/projects/{p}/mail/status`、`GET …/mail/logs` 查状态与日志。

## API Keys（主令牌 / Console 管理）

```sh
curl -X POST $BASE/api/projects/demo/api-keys \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"server-sync","scopes":["data.collections"],"expires_in_days":90}'
# 201 {"key":"jm_key_...","api_key":{...}}   明文只显示这一次
curl $BASE/api/projects/demo/collections/customers \
  -H "Authorization: Bearer jm_key_..."
```

- `GET /api/projects/{p}/api-keys` 列表（含可用 scope 表）；
  `DELETE /api/projects/{p}/api-keys/{id}` 撤销，立即生效。
- scope 即权限名（见[核心概念](concepts.md#权限)）；key 绑定
  project，错 project/缺 scope 403，未知/撤销/过期 401。
- key 不能管理 key、不能进 Console/MCP/应用管理。

## 数据分叉 fork/merge/undo（主令牌）

Agent/MCP 写数据先落分叉变更集，人工审查后合并——
Forkbase 式审查流。Console「分叉审查」页是图形界面。

| 方法 | 路径 | 说明 |
|---|---|---|
| GET/POST | `/api/forks` | 列表（`?project=&status=`）/ 建分叉 `{project,title?}` |
| GET | `/api/forks/{id}` | diff 视图（文档级增删改 + 字段级差异 + 冲突标记） |
| POST | `/api/forks/{id}/write` | 写操作 `{op:"kv_put|kv_delete|doc_put|doc_delete",...}` |
| POST | `/api/forks/agent-write` | 建分叉并写一次，返回 diff |
| POST | `/api/forks/{id}/merge` | `{strategy:"fail|fork|main"}`，默认 fail（冲突 409 不应用） |
| POST | `/api/forks/{id}/reject` | 丢弃分叉 |
| POST | `/api/forks/{id}/undo` | 撤销已合并（`{force}` 强行恢复） |

## APP 管理与商店（主令牌）

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/api/apps/import` | `{path}` 导入本机目录或 .zip（≤64 MiB、≤2000 文件） |
| POST | `/api/apps/{id}/approve` | `{permissions?}` 批准权限（缺省全批，须为声明子集） |
| POST | `/api/apps/{id}/uninstall` | `{delete_data}` 卸载（内置 APP 不可卸载） |
| POST | `/api/apps/{id}/rollback` | 与最新备份版交换回滚，数据不动 |
| POST | `/api/apps/generate` | AI 生成 APP 草稿 `{prompt,revise_app_id?}` |
| POST | `/api/apps/drafts/{id}/install` | 确认安装草稿（即批准其权限） |
| DELETE | `/api/apps/drafts/{id}` | 丢弃草稿 |
| GET | `/api/store/catalog` | 精选目录 + 已装/可更新状态 |
| POST | `/api/store/install` | `{kind:"catalog|url|github",id|url|repo}` 安装（不自动批准） |
| POST | `/api/playground/token` | Playground 取 project 令牌（外壳宿主用） |
| GET | `/apps-preview/{draft_id}` | AI 草稿预览入口，重定向到草稿独立 origin |

安装本身不授予权限：新装/新增权限保持待批准，批准后才生效。
URL 安装仅 https + SSRF 校验；GitHub 支持
`owner/repo[@ref]` 与仓库 URL。

## MCP（主令牌）

外部 AI 经 `jm-mcp` stdio server 接入，daemon 侧开关默认关、
写操作待批准、审计留痕。HTTP 面：

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/api/mcp/call` | `{tool,arguments}`；工具结果统一 `{ok,result|error}` |
| GET | `/api/mcp/status` | 开关、待批准队列、最近审计 |
| POST | `/api/mcp/config` | `{enabled}` 开关 |
| POST | `/api/mcp/pending/{id}/{approve\|reject}` | 批准/拒绝待办 |

工具共 7 个：读 `list_apps`、`app_status`、`read_data`、
`list_tasks` 直接执行；写 `submit_app`、`write_data`
（落分叉审查）、`create_task` 只入队待批准。无任意 JS
执行工具。客户端配置见仓库 `skills/jmspace/SKILL.md`。

## 日志（主令牌 / Console）

```sh
curl "$BASE/api/logs?level=error&source=http&project=demo&q=timeout&limit=50" \
  -H "Authorization: Bearer $TOKEN"
```

统一日志（请求/函数/任务/MCP/认证/备份/安全等），环形保留
`JM_LOG_MAX_ROWS` 默认 5 万条；脱敏不记令牌与请求体。
参数：`level`、`source`、`project`、`q`（子串）、`from`/`to`
（Unix 秒或毫秒）、`limit`（默认 100，≤500）、`offset`。
响应含 `total` 与近 24h 按级别/source 统计。

## Console API

`/api/console/…` 是管理后台的接口面（Console session +
CSRF），覆盖总览、数据浏览、用户/邀请/OAuth 配置、APP、
任务、日志、备份、API Keys、消息、MCP、AI 配置与用量。
它是内部接口、随版本演进，外部集成请用上面的公开 API；
模块用法见 [Console 指南](console.md)。
