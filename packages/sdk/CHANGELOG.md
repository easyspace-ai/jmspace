# Changelog

## 0.2.0 — 2027-01-01

- 完整 TypeScript 类型定义（`src/index.d.ts`），覆盖全部模块与错误类型。
- 新增 `JmError`：所有失败统一抛，带 `status` / `code` / `body`
  （此前为普通 `Error`，仅 auth 带 status/code）。
- 新增 `create-jm-app` 脚手架与两种 APP 模板（单文件 / Vite+TS 工程版）。
- 新增 README 快速开始与各模块示例、类型检查示例 `examples/quickstart.ts`。
- 新增对真实 daemon 的集成测试（全模块）与脚手架端到端测试。
- SDK 功能面与 daemon 对齐：kv / collections / query / search / files /
  fn / tasks / auth（含 OAuth、邮箱验证、找回密码）/ realtime /
  webhooks / mail / backup / ai（含流式）。

## 0.1.0 — 2026-12-31

- 首版：health / kv / collections / files / fn / tasks / ai，
  随后随 daemon 迭代补齐 auth / realtime / webhooks / mail / backup /
  query / search / ai 流式（未单独发版）。
