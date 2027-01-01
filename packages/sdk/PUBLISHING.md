# @jmspace/sdk 发布流程（npm）

当前版本 0.2.0，尚未发布到 npm；底座内 APP 通过 workspace/相对路径使用。
正式发布前确认 `@jmspace` npm scope 已注册且发布账号有权限。

## 发版检查单

1. 更新 `CHANGELOG.md` 与 `package.json` 的 `version`
   （语义化：破坏性 API 变更升 major，新增模块升 minor，修复升 patch；
   daemon 协议 `protocol` 号变化时在 CHANGELOG 注明兼容范围）。
2. 全量验证（仓库根目录先 `cargo build -p jm-daemon`）：
   ```sh
   cd packages/sdk
   node test/integration.mjs
   node test/scaffold.mjs
   npx tsc -p tsconfig.json
   ```
3. 检查发布包内容（`files` 字段已限定 src/bin/templates/README 等）：
   ```sh
   npm pack --dry-run
   ```
4. 发布（需要 npm 登录与 2FA）：
   ```sh
   npm publish --access public
   ```
5. 打 git tag `sdk-v<version>` 并推送；模板中
   `templates/project/package.json` 的 `@jmspace/sdk` 依赖版本同步更新。

## 注意

- SDK 零运行时依赖，不要引入；类型定义手写维护在 `src/index.d.ts`，
  改 `src/index.js` 的公开面必须同步改类型与 `examples/quickstart.ts`。
- `create-jm-app` 随包发布（`bin` 字段），模板占位符 `{{APP_ID}}` /
  `{{APP_NAME}}` 由脚手架替换，模板文件本身不要写死具体 APP。
