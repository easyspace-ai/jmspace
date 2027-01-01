# 待办

零构建静态 APP（manifest `"static": true`，daemon 直接托管本目录，
无需 dist）。单文件 `index.html`，原生 JS；后端函数在
`functions/reminders.js`（QuickJS 沙箱）。

- 任务增删改、完成勾选、优先级（高/普通/低）、截止日期、状态筛选与统计
- 清单分组：侧边栏建/删清单（删清单任务保留）、按清单筛选与计数
- 子任务：父任务下添加、进度 x/y、删父任务连带子任务
- 重复任务：每天/每周/每月，完成后自动生成下期（迟完成不生成已逾期下期）
- 拖拽排序：顶层任务 HTML5 拖拽，顺序持久化（`sort` 字段）
- 日历视图：月视图到期分布（逾期红/完成灰 chip）、上下月、点日期填截止日
- 到期提醒：manifest `schedules` 每 5 分钟跑 `reminderCheck` 函数扫描
  到期且勾选提醒的任务，写 `reminders` 集合（同一截止日只提醒一次）；
  本页横幅 + 浏览器 Notification；提醒文档创建触发 `document.created`
  webhook（提醒设置里订阅 URL，接收端按 collection=reminders 过滤）；
  KV `settings.reminder_email` 有值时发到期汇总邮件（需 Console 配 SMTP，
  失败只记日志）。「立即检查提醒」可手动触发同一扫描。
- 数据：daemon collections API，项目 `todo`，集合 `tasks`/`lists`/`reminders`；
  提醒设置在 KV `settings`
- 权限：`data.collections`（任务/清单/提醒）、`data.kv`（提醒设置）、
  `functions`+`tasks`（定时扫描）、`webhooks`（提醒推送订阅）、
  `mail.send`（提醒邮件）；令牌由 daemon 注入 `window.__JM_APP__`。
  升级后新增权限需在启动器/Console 重新批准才生效。
