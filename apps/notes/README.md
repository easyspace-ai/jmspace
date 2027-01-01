# 笔记

零构建静态 APP（manifest `"static": true`，daemon 直接托管本目录，
无需 dist）。单文件 `index.html`，原生 JS。

- 笔记列表 / 新建 / 置顶，编辑自动保存（600ms 防抖）
- 标签：多标签、标签云（按频次大小）、点选多标签 AND 过滤
- 文件夹：一层文件夹新建/重命名/删除（笔记回未分类），编辑器下拉移动
- 图片附件：粘贴 / 拖拽 / 按钮上传走 files API，正文以
  `![name](jm-file:<id>)` 引用（不把轮换令牌写进正文），预览内嵌；
  附件 chip 删除、回收站彻底删除都会清理文件（daemon files DELETE）
- Markdown 预览：标题、粗斜体、删除线、列表、任务列表（预览可勾选
  回写源码）、表格、引用、代码块轻量高亮、链接、图片
- 全文搜索：daemon FTS（trigram，中文子串可搜），失败回退本地扫描
- 回收站：软删（`deleted_at`）、恢复、彻底删除、清空
- 导出 Markdown：单篇导出 .md（frontmatter 含标签/文件夹/时间，
  图片引用改写为 files API 路径）
- 数据：daemon collections API，项目 `notes`；集合 `notes` 文档
  `{id,title,body,pinned,tags,folder,attachments,deleted_at,created_at,updated_at}`，
  集合 `folders` 文档 `{id,name,created_at}`；旧文档字段缺省自动补齐
- 权限：`data.collections` + `files`；令牌由 daemon 注入 `window.__JM_APP__`
