# jmspace 夜间 30 刀晨间总结（2027-01-01）

zhao 2027-01-01 00:53–00:55 定：至少迭代 30 刀、中间不要断、不要再提交 git、
明早他提交、自主规划/测试。本文件是第 30 刀。全部工作只在本地 `main`，
**未推远程**；远程 `easyspace-ai/jmspace` main 仍是 `fcc483b`（打包脚本修复，
本地对应 commit `aea81f3`，快照推送后远程哈希与本地不同）。

## 数字（截至第 29 刀 `47b0fdb`，本文件 commit 后 +1）

- 本地领先远程等价点（`aea81f3`）：30 个 commit（夜间前 1 个 daemon 独立
  BaaS `1029455` + 夜间第 1–29 刀），本文件落盘后 31 个。
- 改动量：194 个文件，+39,536 / −1,406 行（含截图二进制计入文件数）。
  其中文本文件 137 个、PNG 56 个（新增截图 39 张，编号 30–64，
  个别编号复用：32/35/38 各多张）、`.github/workflows/ci.yml` 1 个。
- 版本统一升至 **0.2.0**（workspace / bitable / notes / todo / SDK）。

## 30 刀逐刀清单

| # | 内容 | commit |
|---|---|---|
| 1 | 用户认证：per-project 用户、argon2id、角色、`require_auth` 登录门、Console 用户页 | `ab8dbbb` |
| 2 | Console 重设计：左侧导航、仪表盘真数据卡片、数据表格视图、深浅色 | `a027d4b` |
| 3 | 备份 API：`.jmbak` 快照/校验恢复/定时轮换/导出导入，接回 bitable | `03d115f` |
| 4 | 日志可观测：统一日志（请求/函数/任务/MCP/认证/备份）、脱敏、Console 日志页 | `7bfab4f` |
| 5 | Realtime SSE：变更订阅、回放/resync、回声抑制、bitable 双页实时同步 | `f4e1d11` |
| 6 | 启动器重设计：搜索/键盘导航、最近使用、来源与待批准徽标、健康条 | `18c810a` |
| 7 | API Keys：scope/过期/撤销、明文只显示一次、Console 管理 | `5fcbaa5` |
| 8 | 字段查询（where/orderBy/分页，防注入）+ FTS5 trigram 中文全文搜索 | `fcb4a59` |
| 9 | 浏览器历史/书签：地址栏建议、星标、文件夹、Ctrl/Cmd+D/H | `a6489ca` |
| 10 | 下载管理、页内查找（计数/上下跳）、每站缩放记忆 | `1ca6569` |
| 11 | fork/merge/undo：Agent/MCP 写数据先分叉、字段 diff、批准合并、可撤销 | `6ab9108` |
| 12 | Agent 侧边栏对话式：多步计划、整链一次确认、失败停步可重试 | `9344128` |
| 13 | Webhooks 出站（HMAC 签名/重试/SSRF 防护）+ SMTP 模板邮件 | `287df9e` |
| 14 | AI 网关真流式 SSE（断开取消上游）、用量落账、多模型 profile | `806b20b` |
| 15 | 任务引擎：重试指数退避、本地时区 cron（含 DST）、超时/并发、Console 完整管理 | `e07c1e1` |
| 16 | Playground 升级：结果表格、请求历史回放、片段搜索/导出导入、14 示例真跑 | `901ca4e` |
| 17 | 笔记打磨：标签/文件夹/贴图附件/FTS 搜索/回收站/Markdown 导出 | `01d042e` |
| 18 | 待办打磨：到期提醒接任务引擎、重复/子任务/清单/拖拽排序/日历视图 | `014ab84` |
| 19 | APP 商店：精选一键装（CRM/记账/习惯打卡）、URL/GitHub 安装、统一审批链 | `31a77e0` |
| 20 | 邮箱验证（策略三档）+ 找回密码（防枚举）+ 注册策略（open/invite/closed） | `13ae286` |
| 21 | OAuth 登录：GitHub/Google 预设 + 自定义 OIDC、PKCE、严格邮箱合并策略 | `9286eed` |
| 22 | bitable 降级清零：自动化（触发/动作/日志）、WebDAV 同步、孤儿附件清理、入站 webhook 修好 | `632f25a` |
| 23 | 函数共享 ES 模块 import（循环/穿越拒绝）+ `base.fetchStream` 流式 | `2ab5534` |
| 24 | SDK 完善：全类型定义、`JmError`、create-jm-app 双模板、42 项集成测试 | `af108a3` |
| 25 | 安全加固：修 QuickJS 沙箱 UAF 依赖漏洞 + 静态托管路径穿越真漏洞、限流/CORS/安全头（`docs/security-audit-2027-01-01.md`） | `3fc5b84` |
| 26 | 性能轮：每项目连接池+WAL、列表分页、单遍字段查询；列表 368ms→0.63ms（`docs/perf-2027-01-01.md`） | `6fb230a` |
| 27 | 文档轮：`docs/daemon/` 七篇 1145 行，149 条路由逐条对照、0 死链 | `cc8ef97` |
| 28 | 打包轮：修备份 admin 守卫伪造绕过、todo functions 漏包、0.2.0 发布说明、Linux 包干净环境实跑 | `bf58b87` |
| 29 | 全面自测：`scripts/verify_all.py` 一键全量，修 2 个产品 bug + 3 个脚本竞态 | `47b0fdb` |
| 30 | 本晨间总结 | 本文件 commit |

夜间队列之外、同样未推的 1 个 commit：`1029455` daemon 独立 BaaS
（Console 自托管、单域部署模式、`docs/deploy-daemon.md`），是第 1 刀的地基。

## 验证总览

- 第 29 刀全量自测 **PASS=36 FAIL=0**（`python3 scripts/verify_all.py` 可一键复跑）：
  cargo build/test（88 tests，零警告）、SDK 集成+脚手架、daemon 脚本 19/19、
  外壳脚本 11/11（xvfb 真外壳 + headless Chromium，含两组重启 phase）。
- 每刀均有真实运行验证（curl 矩阵 / mock 服务 / 真外壳手势），不是只跑逻辑测试；
  截图 `docs/screenshots/30–64` 共新增 39 张并逐张读图确认。
- 首轮全量暴露 6 个失败已全修，其中 2 个真产品 bug：bitable realtime 回声写回、
  侧边栏 draft 卡片共用 id 点错版本。细节见 `docs/verification.md` 末尾。

## 未验证清单（不要当已验）

- **Mac 实机**：今晚全部在 Linux/Xvfb 验证。Mac 上 IME、窗口 resize、Cmd 快捷键、
  `*.localhost` APP origin、通知授权、打包 `.app`/DMG 手感均未验（打包脚本逻辑
  已静态复查 + stub 实跑，`--dmg` 与 release 二进制两处旧缺陷已修）。
- **Windows 实机**：全线未验（脚本只静态复查，本机无 pwsh）；打开文件/目录命令
  （`open -R` / `explorer /select` / `xdg-open`）只写了未在对应平台跑。
- **真实外部服务**：真实大模型流式/规划质量（mock 证明链路）、真实 GitHub/Google
  OAuth（无真实 client 凭证）、真实 SMTP 服务商 TLS、真实 WebDAV（坚果云/Nextcloud
  PROPFIND 形状）、真实 https/GitHub 商店下载、公网 webhook 接收端——均未跑。
- **部署**：Docker 镜像未构建（本机无 docker）、systemd 未在真服务器跑、
  通配域名 TLS 未验、GitHub Actions 从未真正运行（ci.yml 放置仍欠，见下）。
- 已知边界（已文档化）：单域模式 APP 令牌同源风险、APP 令牌注入页面可见、
  QuickJS 同进程隔离、函数只从内置 apps 目录加载、Realtime 回放环为内存态、
  FTS 全命中词 ~190–250ms 是 bm25+精确 count 的语义成本、签名/公证/自动更新未做、
  Chrome 扩展加载未测。

## Mac 测试步骤（推送落地后）

```sh
git pull
bash scripts/package-macos.sh --dmg   # 产出 dist-package/jmspace.app 与 DMG
open dist-package/jmspace.app
```

重点验（按风险排序）：

1. 启动器三 APP（多维表格/笔记/待办）能打开、版本显示 v0.2.0、健康条正常；
   todo/notes 升级后新权限会提示重新批准，点批准后数据还在。
2. 中文输入法在地址栏/笔记/多维表格里打字、窗口拖拽 resize、Cmd+T/W/L/D/F/J/H。
3. 设置页配真实模型 → 侧边栏问一句多步指令（看真流式输出与确认卡）；
   Playground 跑一遍示例（含 `await base.kv.set("hello","world")`）。
4. 商店一键装 CRM → 批准 → 录一条客户刷新还在；Console（设置页「打开 Console」）
   登录后看仪表盘/日志/备份页。
5. 多维表格开两个窗口改同一表，看实时同步；下载一个文件看下载页与打开目录。

## 推送说明（等 zhao 拍板）

- 本地领先远程 31 个 commit（含本文件）。按 zhao 指示今晚不推；早上由他决定
  提交方式：Muse 快照推送（需他点审批卡）或他自己处理。
- 快照推送限制：只能推文本。137 个文本文件可推；**56 个 PNG 截图推不了**
  （留在本地仓库，远程截图停在 29 号）；`.github/workflows/ci.yml` 推不了，
  需 zhao 手动把 `docs/ci.yml.txt` 放到 `.github/workflows/ci.yml`
  （今晚已同步更新该副本，含 docs 检查与 SDK scaffold 检查）。
- 本轮无文件删除，快照推送无删除欠账；历史欠账仍在：远程 9 个重构前旧路径
  （`src/*.rs`、`ui/*.html` 等）需手动删除，与本轮无关。
- 推送后应读回远程 main 哈希再确认，不以点击审批为落地依据。
