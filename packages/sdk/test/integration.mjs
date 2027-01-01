// SDK integration test against a real jm-daemon (all modules).
//   cargo build -p jm-daemon && node packages/sdk/test/integration.mjs
// Env: JM_DAEMON_BIN overrides the daemon binary path.
import { spawn } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync, existsSync, statSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { createClient, JmError } from "../src/index.js";

const root = join(dirname(fileURLToPath(import.meta.url)), "..", "..", "..");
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
const PORT = 18797;
const baseUrl = `http://127.0.0.1:${PORT}`;
let passed = 0;
const ok = (cond, desc) => {
  if (!cond) throw new Error(`FAIL: ${desc}`);
  passed++; console.log(`ok: ${desc}`);
};

// ---- mock OpenAI-compatible model ------------------------------------------
const mock = createServer((req, res) => {
  let body = "";
  req.on("data", (c) => (body += c));
  req.on("end", () => {
    const parsed = JSON.parse(body || "{}");
    if (parsed.stream) {
      res.writeHead(200, { "content-type": "text/event-stream" });
      for (const delta of ["你", "好"]) {
        res.write(`data: ${JSON.stringify({ choices: [{ delta: { content: delta } }] })}\n\n`);
      }
      res.write(`data: ${JSON.stringify({ choices: [{ delta: {}, finish_reason: "stop" }], usage: { total_tokens: 3 } })}\n\n`);
      res.end("data: [DONE]\n\n");
    } else {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        choices: [{ message: { role: "assistant", content: "mock 回复" } }],
        usage: { total_tokens: 3 },
      }));
    }
  });
});
await new Promise((r) => mock.listen(0, "127.0.0.1", r));
const mockPort = mock.address().port;

// ---- scratch daemon + test app ----------------------------------------------
const tmp = mkdtempSync(join(tmpdir(), "jm-sdk-test-"));
const dataDir = join(tmp, "data");
const appsDir = join(tmp, "apps");
mkdirSync(join(appsDir, "sdk-test", "functions"), { recursive: true });
writeFileSync(join(appsDir, "sdk-test", "manifest.json"), JSON.stringify({
  id: "sdk-test", name: "SDK Test", version: "0.1.0", entry: "index.html",
  static: true,
  permissions: ["data.kv", "data.collections", "files", "functions", "tasks",
    "ai.chat", "webhooks", "mail.send", "data.backup"],
}));
writeFileSync(join(appsDir, "sdk-test", "index.html"), "<h1>sdk-test</h1>");
writeFileSync(join(appsDir, "sdk-test", "functions", "hello.js"), `
base.route("GET", "/hello", () => ({ message: "hi", items: base.collection("items").list().length }));
base.schedule("ping", () => { base.kv.set("pinged", true); return { pong: true }; });
`);

const daemon = spawn(daemonBin,
  ["--addr", `127.0.0.1:${PORT}`, "--data-dir", dataDir, "--apps-dir", appsDir],
  { env: { ...process.env,
      JM_AI_BASE_URL: `http://127.0.0.1:${mockPort}/v1`,
      JM_AI_MODEL: "mock-model", JM_AI_API_KEY: "test" },
    stdio: ["ignore", "pipe", "pipe"] });
let daemonLog = "";
daemon.stdout.on("data", (c) => (daemonLog += c));
daemon.stderr.on("data", (c) => (daemonLog += c));

try {
  const anon = createClient({ baseUrl, project: "sdk-test" });
  for (let i = 0; ; i++) {
    try { await anon.health(); break; }
    catch { if (i > 50) throw new Error("daemon 未启动:\n" + daemonLog); await new Promise(r => setTimeout(r, 200)); }
  }
  const master = readFileSync(join(dataDir, "master-token"), "utf8").trim();
  const base = createClient({ baseUrl, project: "sdk-test", token: master });
  const other = createClient({ baseUrl, project: "sdk-test", token: master });

  ok((await base.health()).status === "ok", "health");

  // kv
  await base.kv.set("settings", { theme: "dark" });
  ok((await base.kv.get("settings")).theme === "dark", "kv set/get");
  ok((await base.kv.keys()).includes("settings"), "kv keys");
  ok(await base.kv.delete("settings") === true && await base.kv.get("settings") === null, "kv delete");

  // collections + query + search
  const items = base.collection("items");
  await items.put("c1", { name: "张三丰", amount: 120, addr: { city: "上海" } });
  await items.put("c2", { name: "李四", amount: 80, addr: { city: "北京" } });
  ok((await items.get("c2")).name === "李四", "collection put/get");
  ok((await items.list()).length === 2, "collection list");
  const page = await items.query({ where: [{ field: "addr.city", op: "eq", value: "上海" },
    { field: "amount", op: "gte", value: 100 }] });
  ok(page.count === 1 && page.documents[0].name === "张三丰", "collection query");
  const hits = await items.search("张三");
  ok(hits.count >= 1, "collection search (FTS)");
  ok(await items.delete("c1") === true, "collection delete");

  // files
  const file = await base.files.upload("a.txt", "data:text/plain;base64,aGk=");
  ok(!!file.id && !!file.url, "files upload");

  // fn
  const hello = await base.fn("/hello");
  ok(hello.message === "hi" && hello.items === 1, "fn route");

  // tasks
  const job = await base.tasks.create({ name: "ping-job", kind: "function",
    schedule: { interval_secs: 3600 }, params: { function: "ping" } });
  ok(!!job.id, "tasks create");
  ok((await base.tasks.preview({ cron: "0 9 * * 1-5", timezone: "Asia/Shanghai" })).next_runs.length > 0,
    "tasks preview");
  const run = await base.tasks.run(job.id);
  ok(run.status === "succeeded" || run.status === "success", `tasks run (${run.status})`);
  ok((await base.tasks.runs(job.id)).length >= 1, "tasks runs");
  ok((await base.tasks.list()).some((j) => j.id === job.id), "tasks list");
  await base.tasks.update(job.id, { enabled: false });
  ok((await base.tasks.get(job.id)).enabled === false, "tasks update/get");
  ok(await base.tasks.delete(job.id) === true, "tasks delete");

  // auth (project without require_auth: register/login still work)
  const cfg = await base.auth.config();
  ok(typeof cfg.require_auth === "boolean", "auth config");
  await base.auth.register("a@example.com", "password123");
  const me = await base.auth.me();
  ok(me.email === "a@example.com" && me.role === "admin", "auth register/me (首用户 admin)");
  await base.auth.logout();
  ok(await base.auth.me() === null, "auth logout/me null");
  const user = await base.auth.login("a@example.com", "password123");
  ok(user.email === "a@example.com", "auth login");
  await base.auth.changePassword("password123", "password456");
  ok((await base.auth.login("a@example.com", "password456")).email === "a@example.com",
    "auth changePassword");
  ok(base.auth.oauthUrl("github", "/x").includes("/auth/oauth/github/start"), "auth oauthUrl");

  // realtime: other client's write arrives
  const events = [];
  const sub = base.realtime.subscribe({ collections: ["items"],
    onEvent: (ev) => events.push(ev) });
  await new Promise((r) => setTimeout(r, 500));
  await other.collection("items").create({ name: "实时", amount: 1 });
  for (let i = 0; i < 25 && !events.length; i++) await new Promise(r => setTimeout(r, 200));
  sub.close();
  ok(events.some((e) => e.kind === "document.created"), "realtime document.created");

  // webhooks
  const { webhook } = await base.webhooks.create(
    { url: "https://93.184.216.34/hook" /* 公网 IP 字面量: 避开本机 DNS fake-IP 触发 SSRF */, events: ["document.created"] });
  ok(!!webhook.id, "webhooks create");
  ok((await base.webhooks.list()).some((w) => w.id === webhook.id), "webhooks list");
  await base.webhooks.test(webhook.id);
  ok(Array.isArray(await base.webhooks.deliveries(5)), "webhooks test/deliveries");
  ok(await base.webhooks.delete(webhook.id) === true, "webhooks delete");

  // mail: unconfigured -> typed error
  ok((await base.mail.status()).configured === false, "mail status");
  let mailErr = null;
  try { await base.mail.send({ to: "a@example.com", subject: "hi", text: "x" }); }
  catch (e) { mailErr = e; }
  ok(mailErr instanceof JmError && mailErr.status === 503, "mail send 未配置 JmError 503");
  ok(Array.isArray(await base.mail.logs(5)), "mail logs");

  // backup
  const backup = await base.backup.create({ label: "sdk-test" });
  ok(!!backup.id, "backup create");
  ok((await base.backup.list()).some((b) => b.id === backup.id), "backup list");
  const bytes = await base.backup.download(backup.id);
  ok(bytes.byteLength > 0, "backup download");
  const imported = await base.backup.importPackage(bytes);
  ok(!!imported.id, "backup import");
  const sched = await base.backup.setSchedule({ enabled: false, intervalSecs: 86400, keep: 3 });
  ok(sched.keep === 3 && (await base.backup.schedule()).keep === 3, "backup schedule");
  ok(await base.backup.delete(imported.id) === true, "backup delete");

  // ai (mock model)
  ok((await base.ai.status()).configured === true, "ai status");
  ok(await base.ai.chat([{ role: "user", content: "你好" }]) === "mock 回复", "ai chat");
  let deltas = "";
  const streamed = await base.ai.chatStream([{ role: "user", content: "hi" }],
    { onDelta: (t) => (deltas += t) });
  ok(streamed.content === "你好" && deltas === "你好", "ai chatStream");

  // error typing: bad token
  const bad = createClient({ baseUrl, project: "sdk-test", token: "wrong" });
  let err = null;
  try { await bad.kv.get("x"); } catch (e) { err = e; }
  ok(err instanceof JmError && err.status === 401, "JmError 401 on bad token");

  console.log(`\nSDK integration: ${passed} checks passed`);
} finally {
  daemon.kill();
  mock.close();
  rmSync(tmp, { recursive: true, force: true });
}
