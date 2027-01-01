# 多维表格（bitable）— jmspace 第一个真 APP

原 limideck/ketable 的前端（React 19 + Vite + Tailwind），移植为 jmspace
底座 APP：去掉原 Express `server.ts` + GoatBase 后端，数据改走
jm-daemon 的通用能力，同源相对路径调用：

- 每个多维表格（Base）是 project `bitable` 的 `bases` collection 里
  的一个 JSON 文档（整库文档存取，和原后端语义一致）
- 附件上传走 daemon 的 files API（按项目隔离存盘）
- 静态文件由 daemon 托管在 `/apps/bitable/`

适配层只有 `src/services/api.ts`（导出签名与原版一致，UI 组件未改
数据调用方式）。上游仓库缺失的 `src/data/seedData.ts` /
`src/data/templates.ts` 为移植时新写的最小种子/模板。

## 构建与运行

```sh
cd apps/bitable
bun install
bun run build        # 产物 dist/，由 daemon 托管（不入库）
cd ../..
cargo run -p jm-daemon -- --apps-dir apps   # http://127.0.0.1:8787/apps/bitable/
```

外壳启动器点「多维表格」即打开该地址（`JM_DAEMON_URL` 可改 daemon
origin，默认 `http://127.0.0.1:8787`）。

## AI（经底座 AI 网关）

AI 生成/建表/公式/提取/查询/清洗/简报已接回：提示词在适配层
`api.ts` 组装，经 daemon 的 `POST /api/ai/chat` 调用模型（manifest
声明 `ai.chat` 权限）。模型与密钥只配在 daemon（`<data-dir>/ai.json`
或 `JM_AI_*` 环境变量，见仓库根 README），未配置时 UI 显示明确的
未配置状态与配法。

## 后端函数（functions/）

manifest 声明 `functions` 后，`functions/stats.js` 由 daemon
QuickJS 沙箱执行：`GET /api/projects/bitable/fn/stats` 返回各
base 的表/记录计数；`POST /api/projects/bitable/fn/inbound/:baseId`
为入站 webhook（请求头 `x-inbound-token` 须与该 base 的
`inboundToken` 一致，body `{tableId?, values}` 追加一条记录）。
inbound 前缀在 manifest `public_functions` 声明为公开路由（外部
系统无 APP 令牌，靠 per-base `x-inbound-token` 鉴权，UI 自动化弹窗
可重置令牌并复制 curl 示例）；其余函数调用需 APP 能力令牌或
主令牌。`functions/automation.js` 是定时自动化执行器（见下）。

## 自动化 / WebDAV / 孤儿清理（已全部接回，降级清零）

自动化规则存 base 文档，触发器：新增记录 / 字段变更（前端执行）
/ 定时 daily·weekly（daemon 任务引擎每分钟跑
`functions/automation.js`，关浏览器也执行）；动作：更新字段、
AI 填充（仅前端）、Webhook（daemon 消息管线签名/重试/SSRF 校验）、
邮件（daemon SMTP，`mail.send` 权限，未配置时明确报错）、新建记录
（可跨表，标题支持 `{{字段名}}` 引用）。每条规则带执行日志
（最近 20 条，自动化弹窗可展开）。

备份快照接 jm-daemon 项目备份（`data.backup` 权限）：快照覆盖整个
bitable project（全部 base+附件），恢复前 daemon 自动留底、损坏包
校验拒绝；开启 require_auth 时恢复/删除需管理员用户。全库备份包
可在导入导出弹窗直接下载。

WebDAV 同步接 daemon（同 `data.backup` 权限）：配置（地址/账号/
密码/远端目录/定时同步间隔）在导入导出弹窗填写，凭据存 daemon
数据目录 `webdav-bitable.json`（0600）不回显；手动同步先打快照
再 PUT `.jmbak` 到远端，远端列表可拉取回本地快照列表（恢复仍是
显式一步）。`JM_WEBDAV_URL/USERNAME/PASSWORD/DIR` 环境变量优先。

孤儿附件清理接 daemon files API：扫描未被任何文档/KV 引用的文件，
预览清单后确认删除；daemon 删除前重新扫描，只删确认时仍未引用
的 id。
