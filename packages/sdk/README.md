# @jmspace/sdk

jmspace APP 的官方 JS/TS SDK：APP 前端（或服务端脚本）通过它访问
jm-daemon 底座——KV、文档 collections、文件、后端函数、任务、
终端用户认证、Realtime、Webhooks、邮件、备份、AI 网关。
同一份 APP 代码可跑在桌面底座、独立部署的 daemon 服务器、普通浏览器。

零依赖，ESM，Node ≥ 18 / 现代浏览器。TypeScript 类型完整
（`src/index.d.ts`），示例见 `examples/quickstart.ts`（CI 中 tsc 校验）。

## 快速开始

底座内托管的 APP 页面会自动注入 `window.__JM_APP__`（含能力令牌），
只需传 project：

```ts
import { createClient } from "@jmspace/sdk";

const base = createClient({ baseUrl: location.origin, project: "crm" });
await base.kv.set("settings", { theme: "dark" });
const customers = base.collection("customers");
await customers.create({ name: "张三", amount: 120 });
```

服务端脚本用项目 API Key（Console「API Keys」创建，`jm_key_…`，
绑定 project + scope，可撤销；切勿放进浏览器代码）：

```ts
const base = createClient({
  baseUrl: "https://base.example.com",
  project: "crm",
  token: process.env.JM_API_KEY,
});
```

新建 APP 用脚手架（单文件版零构建，工程版 Vite + TS）：

```sh
node bin/create-jm-app.mjs my-crm --name 我的CRM                    # 单文件
node bin/create-jm-app.mjs my-crm --name 我的CRM --template project # 工程版
```

生成后在底座启动器「安装 APP」导入目录，批准 manifest 声明的权限即可打开。

## 权限

每个模块对应 manifest 权限，安装时用户批准、daemon 每次请求复检：

| 模块 | 权限 | 模块 | 权限 |
|---|---|---|---|
| `kv` | `data.kv` | `realtime` | 随数据权限过滤 |
| `collection` | `data.collections` | `webhooks` | `webhooks` |
| `files` | `files` | `mail` | `mail.send` |
| `fn` | `functions` | `backup` | `data.backup` |
| `tasks` | `tasks` | `ai` | `ai.chat` |

## 各模块示例

### KV
```ts
await base.kv.set("settings", { theme: "dark" });
const settings = await base.kv.get("settings"); // 不存在 -> null
const keys = await base.kv.keys();
await base.kv.delete("settings");
```

### Collections / 字段查询 / 全文搜索
```ts
const customers = base.collection("customers");
await customers.put("c1", { name: "张三", amount: 120, addr: { city: "上海" } });
const doc = await customers.get("c1");
const { documents, count } = await customers.query({
  where: [{ field: "addr.city", op: "eq", value: "上海" },
          { field: "amount", op: "gte", value: 100 }],
  orderBy: [{ field: "amount", dir: "desc" }], limit: 50, offset: 0,
}); // op: eq/ne/gt/gte/lt/lte/contains/in，点路径嵌套
const hits = await customers.search("张三"); // FTS5 trigram，中文子串可搜
await customers.delete("c1");
```

### 文件
```ts
const file = await base.files.upload("a.png", dataUrl); // data:<mime>;base64,…
console.log(file.url);
```

### 后端函数（APP 自带 JS，QuickJS 沙箱）
```ts
const stats = await base.fn("/stats");
await base.fn("/inbound/base-1", { method: "POST", body: { values: { a: 1 } } });
```
函数写在 APP 的 `functions/*.js`，`base.route("GET", "/stats", handler)`，
可 `import` `functions/lib/*.js` 共享模块；函数内可用
`base.kv / base.collection / base.ai / base.fetch / base.fetchStream / base.user`。

### 任务（cron / 间隔 / 爬虫）
```ts
const job = await base.tasks.create({
  name: "hourly-stats", kind: "function",
  schedule: { cron: "0 9 * * 1-5", timezone: "Asia/Shanghai" },
  params: { function: "stats" }, max_retries: 2,
});
const { next_runs } = await base.tasks.preview(job.schedule);
const run = await base.tasks.run(job.id);       // 立即跑，等结果
const runs = await base.tasks.runs(job.id, 20); // 运行记录（含日志）
```

### 终端用户认证（项目级）
```ts
const cfg = await base.auth.config(); // require_auth / 注册策略 / OAuth 提供方
await base.auth.register("a@example.com", "password123"); // 首用户为 admin
const me = await base.auth.me();      // {id, email, role} | null
await base.auth.login("a@example.com", "password123");
await base.auth.logout();
location.href = base.auth.oauthUrl("github", "/apps/crm/"); // OAuth 登录
```
项目开启 `require_auth` 后，数据/fn/AI 调用除 APP 令牌外还须登录用户；
浏览器走 HttpOnly cookie，SDK 自动处理。

### Realtime
```ts
const sub = base.realtime.subscribe({
  collections: ["customers"],
  onEvent: (ev) => console.log(ev.kind, ev.doc_id), // document.created 等
  onResync: () => reload(),  // 错过回放窗口，重新拉取
});
sub.close(); // 自动重连 + Last-Event-ID 回放；自身写入默认过滤
```

### Webhooks / 邮件
```ts
const { webhook } = await base.webhooks.create({
  url: "https://example.com/hook", events: ["document.created", "task.failed"],
}); // secret 只显示一次，投递带 HMAC-SHA256 签名、失败重试
await base.webhooks.trigger(url, { any: "payload" }); // 一次性通知

await base.mail.send({ to: "a@example.com", subject: "你好 {{name}}",
  text: "欢迎", vars: { name: "张三" } }); // SMTP 在 daemon 配置
```

### 备份
```ts
const backup = await base.backup.create({ label: "上线前" });
const bytes = await base.backup.download(backup.id);   // .jmbak 包
await base.backup.importPackage(bytes);
await base.backup.restore(backup.id); // 恢复前自动快照当前状态
await base.backup.setSchedule({ enabled: true, intervalSecs: 86400, keep: 7 });
```

### AI 网关（模型与密钥在 daemon，APP 不接触）
```ts
const reply = await base.ai.chat([{ role: "user", content: "你好" }]);
await base.ai.chatStream(msgs, { onDelta: (t) => render(t) });
const status = await base.ai.status();
```

## 错误处理

所有失败抛 `JmError`（网络层错误除外）：`status` 为 HTTP 状态码，
`code` 为 daemon 机器可读错误码（如 `mail_not_configured`），
`body` 为错误载荷。

```ts
import { JmError } from "@jmspace/sdk";
try { await base.mail.send(...); }
catch (e) {
  if (e instanceof JmError && e.code === "mail_not_configured") { /* 提示去 Console 配 SMTP */ }
  else throw e;
}
```

## 测试

```sh
cargo build -p jm-daemon           # 仓库根目录
node test/integration.mjs          # 全模块对真实 daemon（42 项）
node test/scaffold.mjs             # 脚手架生成->导入->批准->打开写入
npx tsc -p tsconfig.json           # 类型 + 示例检查
```

发布流程见 `PUBLISHING.md`，变更记录见 `CHANGELOG.md`。
