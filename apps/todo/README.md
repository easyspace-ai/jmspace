# 待办

零构建静态 APP（manifest `"static": true`，daemon 直接托管本目录，
无需 dist）。单文件 `index.html`，原生 JS。

- 任务增删改、完成勾选、优先级（高/普通/低）、截止日期
- 按状态筛选（全部/未完成/已完成/已逾期）、统计（未完成/今天截止/
  已逾期/已完成/完成率）、清除已完成
- 数据：daemon collections API，项目 `todo`、集合 `tasks`，
  文档 `{id,title,done,priority,due,created_at,updated_at,done_at}`
- 权限：仅 `data.collections`；令牌由 daemon 注入 `window.__JM_APP__`
