# Console 指南

管理后台由 daemon 自己托管：打开 `<daemon 地址>/console`，
粘贴主令牌（`cat <data-dir>/master-token`）登录。换得
HttpOnly session cookie（7 天），写操作带 CSRF 防护，
登录失败按 IP 限速（`POST /console/login` 登录、
`POST /console/logout` 登出）。没有账号密码登录——主令牌是唯一凭证，
请像保管 root 密码一样保管它。`--no-auth` 时 Console
免登录开放，仅限本地开发。

左侧导航四组 12 个模块，支持跟随系统/浅色/深色主题。

## 概览

- **总览**：版本、数据量、APP/项目清单、近 24h 错误/警告
  日志数、AI 配置状态；快捷跳数据浏览与日志。

## 数据

- **数据**：按 project 浏览与编辑——KV 表格增删改；
  collections 文档表格/JSON 双视图、字段筛选、分页；
  文件列表下载/删除。这是查数改数的正门，不用写代码。
- **分叉审查**：Agent/MCP 写入的待合并变更集。看 diff
  （文档级 + 字段级）、冲突标记，批准合并 / 拒绝丢弃 /
  已合并的撤销（undo）。
- **用户**：按 project 管理终端用户——创建（首个为 admin）、
  改角色、禁用、重置密码、邮箱验证状态；`require_auth`
  开关；注册策略（open/invite/closed）与邀请码
  （明文只显示一次）；邮箱验证策略；OAuth provider 配置
  （GitHub/Google/自定义 OIDC，secret 不回显，页面给出
  回调地址）。

## 运行

- **APP**：已装 APP 列表（来源/版本/批准状态）、批准权限、
  卸载（可选删数据）、打开入口。
- **任务**：新建/编辑/启停/删除定时任务，预览下次运行，
  立即运行，看运行历史与日志。manifest 声明的任务仅可启停。
- **日志**：统一日志查询（级别/source/project/关键词/时间），
  分页浏览。
- **备份**：按 project 立即快照、下载/导入/恢复/删除、
  定时备份设置（间隔 + 保留份数）。WebDAV 同步不在
  Console，走 API/SDK 或 APP 内配置。

## 接入

- **API Keys**：按 project 创建（明文只显示一次，立即保存）、
  查看 scope/过期/最近使用、撤销。
- **消息**：Webhook 订阅增删、测试投递、投递记录；
  SMTP 配置 + 测试邮件；邮件发送日志。
- **MCP**：外部 AI 接入开关（默认关）、待批准队列
  （提交 APP/写数据/建任务）批准或拒绝、审计记录、
  客户端配置 JSON 一键复制。
- **AI**：模型配置（默认 + 命名 profile）、测试连接、
  近 7 天用量统计（按 project/profile/天）。

## 典型流程

**给独立部署的多维表格加登录门**：Console「用户」页选
bitable project → 创建首个 admin → 打开 `require_auth` →
注册策略按需设 invite/closed。之后未登录打开多维表格
拿不到数据，登录后正常使用。

**批准外部 AI 提交的 APP**：MCP 页打开开关 → 外部 AI
submit 后队列出现待办 → 看权限清单与内容预览 → 批准
安装（权限同时批准）或拒绝。

**恢复误删数据**：备份页选 project → 选恢复点恢复
（恢复前自动建 pre-restore 快照，恢复错了还能再回来）。
