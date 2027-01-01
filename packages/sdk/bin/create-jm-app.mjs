#!/usr/bin/env node
// create-jm-app — scaffold a jmspace APP from the bundled templates.
//   node create-jm-app.mjs <app-id> [--name 显示名] [--template single-file|project] [--dir 目标目录]
// 无第三方依赖。生成后在底座启动器「安装 APP」导入该目录，
// 批准权限即可打开；工程版先 bun/npm install && build。
import { cpSync, existsSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const args = process.argv.slice(2);
const opt = (flag, dflt) => {
  const i = args.indexOf(flag);
  return i >= 0 ? args[i + 1] : dflt;
};
const appId = args.find((a) => !a.startsWith("--") && args[args.indexOf(a) - 1]?.startsWith("--") !== true);
if (!appId || !/^[a-z][a-z0-9-]{1,63}$/.test(appId)) {
  console.error("用法: create-jm-app <app-id> [--name 显示名] [--template single-file|project] [--dir 目录]");
  console.error("app-id: 小写字母开头，仅 a-z0-9-，2-64 字符");
  process.exit(1);
}
const template = opt("--template", "single-file");
if (!["single-file", "project"].includes(template)) {
  console.error(`未知模板: ${template}（可选 single-file / project）`);
  process.exit(1);
}
const name = opt("--name", appId);
const dest = resolve(opt("--dir", appId));
if (existsSync(dest) && readdirSync(dest).length > 0) {
  console.error(`目标目录非空: ${dest}`);
  process.exit(1);
}
const src = join(dirname(fileURLToPath(import.meta.url)), "..", "templates", template);
cpSync(src, dest, { recursive: true });

const walk = (dir) => readdirSync(dir).flatMap((f) => {
  const p = join(dir, f);
  return statSync(p).isDirectory() ? walk(p) : [p];
});
for (const file of walk(dest)) {
  const text = readFileSync(file, "utf8");
  const out = text.replaceAll("{{APP_ID}}", appId).replaceAll("{{APP_NAME}}", name);
  if (out !== text) writeFileSync(file, out);
}
console.log(`已生成 ${template} APP「${name}」(${appId}) -> ${dest}`);
console.log(template === "project"
  ? "下一步: cd 进目录 bun install && bun run build，然后在底座启动器「安装 APP」导入该目录并批准权限。"
  : "下一步: 在底座启动器「安装 APP」导入该目录，批准权限后打开。");
