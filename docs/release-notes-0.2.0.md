# jmspace 0.2.0 发布说明

本地应用底座 + 独立 BaaS Daemon。浏览器外壳（纯 Rust host + CEF 158）
与 jm-daemon（Axum + SQLite + QuickJS）可同机集成，也可把 Daemon
单独部署到服务器、多维表格等 APP 脱离浏览器使用。

## 形态

- **本地底座**：`jmspace.app` / Linux tar.gz / Windows zip，解压即跑；
  数据在平台数据目录（Mac `~/Library/Application Support/jmspace`、
  Windows `%APPDATA%\jmspace`、Linux `~/.local/share/jmspace`）。
- **独立 BaaS**：单二进制 `jm-daemon`，自带 `/console` 管理后台、
  通配域名或 `--single-domain` 部署、systemd/Docker 示例见
  `docs/deploy-daemon.md` 与 `docs/daemon/`。
- **外部 AI 接入**：`jm-mcp` stdio MCP server + `skills/jmspace/SKILL.md`，
  提交的 APP/数据写/任务一律进待批准队列。

## 30 刀功能清单（2026-12-31 → 2027-01-01）

### 底座与外壳
1. 纯 Rust host + CEF 外壳：多标签、地址栏、Agent 侧边栏、启动器
2. Monorepo 多 crate：jm-contracts / jm-daemon / jm-shell /
   jm-headless / jm-mcp / SDK / apps，Daemon 可独立部署
3. 多维表格（ketable 前端）移植为内置 APP，后端整块换成 Daemon
4. 底座一体化：外壳守护 Daemon、manifest 注册表、能力令牌权限复检
5. Agent 侧边栏 CDP 工具：提取文本/链接/表格、截图、点击、填表、存入多维表格
6. AI 网关：模型配置/密钥只在 Daemon，APP 经 `ai.chat` 权限调用
7. JS 自定义路由/函数：QuickJS 沙箱、能力 API、热重载、资源上限
8. 任务引擎：cron/interval、function/crawl 任务、运行日志、SSRF 防护
9. 笔记/待办真 APP（零构建静态托管）
10. AI 实时创建 APP：生成→预览→确认保存→改版/回滚，数据隔离保留
11. APP 安装/权限审批 + 每 APP 独立 origin（`<app>.localhost`）
12. 三平台打包 + 首次运行（数据目录自动建、设置表单）
13. 设置页 + JS Playground（宿主代理调用，页面不持有令牌）
14. MCP Server + Skill（待批准队列、审计、开关默认关）
15. 打包修复：Mac 包强制 release 二进制、`--dmg` 参数不再被吃

### Daemon BaaS 化
16. 独立 BaaS 定位 + `/console` 管理后台（数据浏览器/APP/任务/MCP/AI）
17. 用户认证：项目级用户、require_auth 门、admin/member、session 撤销
18. Console 重设计：侧边导航、仪表盘、数据表格视图、深色主题
19. 项目备份 API：快照/恢复/导出导入/定时轮换（.jmbak 校验）
20. 统一可观测日志 + Console 日志页
21. Realtime SSE 变更流（可重放）+ SDK + 多维表格实时刷新
22. 启动器重设计：搜索、最近使用、健康条
23. 项目 API Keys：scope/过期/撤销、Console 管理
24. Collections 字段查询 + FTS5 全文搜索
25. 浏览器历史/书签 + 地址栏建议
26. 下载管理、页内查找、按站缩放
27. fork/merge/undo：Agent 数据写先分叉、diff、批准合并、逐行撤销
28. 对话式 Agent 侧边栏 + 多步计划
29. 出站 Webhooks + SMTP 邮件（messaging）
30. AI 网关流式输出、用量统计、多模型配置
31. 任务引擎增强：失败重试、cron 时区、超时/并发、Console 任务管理
32. Playground 升级：表格结果、请求历史、片段工具、编辑器高亮
33. 笔记升级：标签/文件夹/图片附件/全文搜索/回收站/Markdown 导出
34. 待办升级：清单/子任务/重复/拖拽排序/日历/到期提醒
35. APP 商店页：精选目录、URL/GitHub 安装
36. Auth 增强：邮箱验证、找回密码、注册策略
37. OAuth2/OIDC 登录：GitHub/Google/自定义、PKCE、账号合并策略
38. 多维表格清降级：自动化邮件/建记录/定时+日志、WebDAV 同步、孤儿附件清理
39. 函数共享 ES 模块（functions/lib）+ `base.fetchStream` 流式
40. SDK 0.2.0：类型、JmError、create-jm-app 模板、集成测试
41. 安全加固：限速、CORS 白名单、安全响应头、body 上限、依赖漏洞升级、审计补齐
42. 性能：每项目连接池 + WAL、列表分页、字段查询单遍、bench 报告
43. Daemon 文档站：quickstart/概念/API 参考/Console/部署运维/APP 开发/FAQ
44. 本刀：备份 restore/delete 守卫真验 Console session（堵伪造
    `jm_console=` Cookie 绕过）、权限表去重、打包补 todo functions、
    版本统一 0.2.0、Linux 包干净 HOME 全回归

（编号为功能块计数，夜间 30 刀与此前 15 块合并列示。）

## 已知未验 / 限制

- Mac/Windows 实机手感（IME、resize、快捷键）、签名/公证/自动更新未做；
  首次打开需绕 Gatekeeper/SmartScreen（README 有说明）。
- Docker 镜像、systemd unit、通配域名 + TLS 未在真实服务器实测。
- 真实模型生成质量需配模型后验（开发期用 mock 全链路验证）。
- Chrome 扩展仅内容脚本类预期可用，未实测。
- Cron 本地时区已支持；Obscura 无头 JS 渲染抓取未接入
  （HeadlessEngine trait 为接入点）。
