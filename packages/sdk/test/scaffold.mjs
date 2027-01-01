// create-jm-app end-to-end: scaffold -> import into daemon ->
// approve permissions -> open app page -> write/read via the
// injected capability token (the exact path a user takes).
//   cargo build -p jm-daemon && node packages/sdk/test/scaffold.mjs
import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, existsSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { createClient } from "../src/index.js";

const sdkDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const root = join(sdkDir, "..", "..");
const daemonBin = resolveDaemonBin(root);

// CI builds only --release, local dev usually only debug, and a stale
// debug binary can sit next to a fresh release one. So: honor
// JM_DAEMON_BIN, else pick the newest of debug/release that exists.
function resolveDaemonBin(repoRoot) {
  if (process.env.JM_DAEMON_BIN) return process.env.JM_DAEMON_BIN;
  const exe = process.platform === "win32" ? ".exe" : "";
  const candidates = ["debug", "release"].map((p) =>
    join(repoRoot, "target", p, `jm-daemon${exe}`));
  const found = candidates.filter((p) => existsSync(p));
  if (!found.length) {
    throw new Error(
      `jm-daemon binary not found. Run \`cargo build -p jm-daemon\` first, ` +
      `or set JM_DAEMON_BIN. Looked at: ${candidates.join(", ")}`);
  }
  found.sort((a, b) => statSync(b).mtimeMs - statSync(a).mtimeMs);
  return found[0];
}
const PORT = 18798;
const origin = `http://127.0.0.1:${PORT}`;
const tmp = mkdtempSync(join(tmpdir(), "jm-scaffold-test-"));
let passed = 0;
const ok = (c, d) => { if (!c) throw new Error(`FAIL: ${d}`); passed++; console.log(`ok: ${d}`); };

// scaffold both templates; placeholders must be substituted
for (const [template, id] of [["single-file", "my-notes"], ["project", "my-crm"]]) {
  const out = execFileSync("node",
    [join(sdkDir, "bin/create-jm-app.mjs"), id, "--name", "我的应用",
     "--template", template, "--dir", join(tmp, id)], { encoding: "utf8" });
  const manifest = JSON.parse(readFileSync(join(tmp, id, "manifest.json"), "utf8"));
  ok(manifest.id === id && manifest.name === "我的应用", `${template} 脚手架 manifest`);
  ok(!out.includes("{{"), `${template} 脚手架输出无占位符`);
}
ok(readFileSync(join(tmp, "my-crm/src/main.ts"), "utf8").includes("@jmspace/sdk"),
  "project 模板使用 SDK");
ok(!readFileSync(join(tmp, "my-notes/index.html"), "utf8").includes("{{"),
  "single-file 模板占位符已替换");

const dataDir = join(tmp, "data");
const appsDir = join(tmp, "apps");
mkdirSync(appsDir, { recursive: true });
const daemon = spawn(daemonBin,
  ["--addr", `127.0.0.1:${PORT}`, "--data-dir", dataDir, "--apps-dir", appsDir],
  { stdio: ["ignore", "pipe", "pipe"] });
try {
  for (let i = 0; ; i++) {
    try { if ((await fetch(`${origin}/health`)).ok) break; } catch { /* retry */ }
    if (i > 50) throw new Error("daemon 未启动");
    await new Promise((r) => setTimeout(r, 200));
  }
  const master = readFileSync(join(dataDir, "master-token"), "utf8").trim();
  const auth = { authorization: `Bearer ${master}`, "content-type": "application/json" };

  // import (starts unapproved) -> approve -> registry shows it
  let res = await fetch(`${origin}/api/apps/import`, {
    method: "POST", headers: auth,
    body: JSON.stringify({ path: join(tmp, "my-notes") }),
  });
  ok(res.ok, `导入 APP (${res.status})`);
  res = await fetch(`${origin}/api/apps/my-notes/approve`, {
    method: "POST", headers: auth, body: JSON.stringify({}),
  });
  ok(res.ok, `批准权限 (${res.status})`);
  const apps = await (await fetch(`${origin}/api/apps`, { headers: auth })).json();
  const mine = (apps.apps ?? apps).find((a) => a.id === "my-notes");
  ok(!!mine, "注册表含脚手架 APP");

  // open the app page on its own origin; token is injected.
  // (Host header override: *.localhost system DNS may not be loopback.)
  const { request } = await import("node:http");
  const page = await new Promise((resolve, reject) => {
    request({ host: "127.0.0.1", port: PORT, path: "/",
      headers: { host: `my-notes.localhost:${PORT}` } }, (res) => {
      let data = "";
      res.on("data", (c) => (data += c));
      res.on("end", () => resolve(data));
    }).on("error", reject).end();
  });
  ok(page.includes("我的应用"), "APP 页面打开");
  const token = page.match(/__JM_APP__\s*=\s*(\{[^<]*\})/)?.[1];
  ok(!!token, "页面注入 __JM_APP__");
  const injected = { // 注入的是 JS 字面量而非 JSON
    project: token.match(/project:"([^"]+)"/)[1],
    token: token.match(/token:"([^"]+)"/)[1],
  };
  const base = createClient({ baseUrl: origin, project: injected.project, token: injected.token });
  await base.collection("items").create({ text: "脚手架写入" });
  const docs = await base.collection("items").list();
  ok(docs.some((d) => d.text === "脚手架写入"), "注入令牌写读数据");

  console.log(`\nScaffold e2e: ${passed} checks passed`);
} finally {
  daemon.kill();
  rmSync(tmp, { recursive: true, force: true });
}
