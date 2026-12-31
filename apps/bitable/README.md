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
调用需 APP 能力令牌或主令牌。函数 API 与限额见仓库根 README。

## 降级（底座尚未提供的能力）

自动化 webhook 与入站令牌、备份快照、WebDAV 同步、孤儿附件清理：
`api.ts` 返回明确的未配置错误或空状态，UI 不崩、不假装成功。
等底座补任务引擎、备份能力后再接。
