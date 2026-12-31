# 笔记

零构建静态 APP（manifest `"static": true`，daemon 直接托管本目录，
无需 dist）。单文件 `index.html`，原生 JS。

- 笔记列表 / 新建 / 删除 / 搜索 / 置顶，编辑自动保存（600ms 防抖）
- Markdown 源码编辑 + 预览（标题、粗斜体、列表、引用、代码块、链接）
- 数据：daemon collections API，项目 `notes`、集合 `notes`，
  文档 `{id,title,body,pinned,created_at,updated_at}`
- 权限：仅 `data.collections`；令牌由 daemon 注入 `window.__JM_APP__`
