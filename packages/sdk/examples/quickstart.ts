// Type-checked example covering every SDK module (tsc --noEmit).
// Mirrors the README snippets; not executed by the test suite.
import { createClient, JmError, type AuthUser } from "../src/index.js";

interface Customer { id?: string; name: string; amount: number; addr: { city: string } }

const base = createClient({ baseUrl: location.origin, project: "crm" });

export async function demo(): Promise<void> {
  const health = await base.health();
  console.log(health.version);

  // KV
  await base.kv.set("settings", { theme: "dark" });
  const settings = await base.kv.get<{ theme: string }>("settings");
  const keys: string[] = await base.kv.keys();
  await base.kv.delete("settings");
  console.log(settings?.theme, keys);

  // Collections + query + search
  const customers = base.collection<Customer>("customers");
  const created = await customers.create({ name: "张三", amount: 120, addr: { city: "上海" } });
  await customers.put("c2", { name: "李四", amount: 80, addr: { city: "北京" } });
  const one = await customers.get("c2");
  const all = await customers.list();
  const page = await customers.query({
    where: [
      { field: "addr.city", op: "eq", value: "上海" },
      { field: "amount", op: "gte", value: 100 },
    ],
    orderBy: [{ field: "amount", dir: "desc" }],
    limit: 50, offset: 0,
  });
  const hits = await customers.search("张三", { limit: 10 });
  await customers.delete(created.id ?? "c2");
  console.log(one?.name, all.length, page.count, hits.count);

  // Files
  const file = await base.files.upload("a.txt", "data:text/plain;base64,aGk=");
  console.log(file.url);

  // Backend functions
  const stats = await base.fn<{ total: number }>("/stats");
  await base.fn("/inbound/x", { method: "POST", body: { values: { a: 1 } } });
  console.log(stats.total);

  // Tasks
  const job = await base.tasks.create({
    name: "hourly", kind: "function",
    schedule: { interval_secs: 3600 }, params: { function: "stats" },
    max_retries: 2,
  });
  await base.tasks.update(job.id, { enabled: false });
  const preview = await base.tasks.preview({ cron: "0 9 * * 1-5", timezone: "Asia/Shanghai" });
  const run = await base.tasks.run(job.id);
  const runs = await base.tasks.runs(job.id, 5);
  const jobs = await base.tasks.list();
  console.log(preview.next_runs, run.status, runs.length, jobs.length);
  await base.tasks.delete(job.id);

  // Auth
  const cfg = await base.auth.config();
  if (cfg.require_auth) {
    await base.auth.register("a@example.com", "password123");
    const me: AuthUser | null = await base.auth.me();
    console.log(me?.email, me?.role);
    await base.auth.changePassword("password123", "password456");
    await base.auth.login("a@example.com", "password456");
    await base.auth.logout();
  }
  const oauth = base.auth.oauthUrl("github", "/apps/crm/");
  console.log(oauth);

  // Realtime
  const sub = base.realtime.subscribe({
    collections: ["customers"],
    onEvent: (ev) => console.log(ev.kind, ev.doc_id),
    onResync: () => console.log("resync"),
    onError: (err) => console.error(err.status),
  });
  sub.close();

  // Webhooks + mail
  const { webhook } = await base.webhooks.create({
    url: "https://example.com/hook", events: ["document.created"],
  });
  await base.webhooks.test(webhook.id);
  const deliveries = await base.webhooks.deliveries(10);
  const hooks = await base.webhooks.list();
  await base.webhooks.delete(webhook.id);
  console.log(deliveries.length, hooks.length);
  try {
    await base.mail.send({
      to: "a@example.com", subject: "你好 {{name}}",
      text: "欢迎", vars: { name: "张三" },
    });
  } catch (e) {
    if (e instanceof JmError && e.code === "mail_not_configured") {
      console.log("SMTP 未配置");
    } else throw e;
  }
  const mailStatus = await base.mail.status();
  const mailLogs = await base.mail.logs(5);
  console.log(mailStatus.configured, mailLogs.length);

  // Backup
  const backup = await base.backup.create({ label: "手动" });
  const bytes = await base.backup.download(backup.id);
  const imported = await base.backup.importPackage(bytes);
  const schedule = await base.backup.schedule();
  await base.backup.setSchedule({ enabled: true, intervalSecs: 86400, keep: 7 });
  const backups = await base.backup.list();
  console.log(backups.length, imported.id, schedule.keep);
  await base.backup.restore(backup.id);
  await base.backup.delete(backup.id);

  // AI
  const aiStatus = await base.ai.status();
  if (aiStatus.configured) {
    const reply: string = await base.ai.chat(
      [{ role: "user", content: "你好" }], { temperature: 0.7 });
    const streamed = await base.ai.chatStream(
      [{ role: "user", content: "写首诗" }],
      { onDelta: (t) => console.log(t) });
    console.log(reply, streamed.content, streamed.usage?.total_tokens);
  }
}
