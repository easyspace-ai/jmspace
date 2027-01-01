// Scheduled automation rules (night slice 22): the daemon task
// engine runs `automationTick` every minute (manifest schedule);
// rules with trigger "schedule" that are due (daily/weekly at
// HH:MM daemon-local time, not yet run today) execute here, so
// they fire even with no browser open. Record-created /
// field-changed rules run in the frontend (App.tsx) where the
// edit happens; both paths append to rule.logs (cap 20).
//
// Actions: webhook (base.webhook.trigger, signed/retried/SSRF-
// checked), email (base.mail.send), updateField (set the field
// on every record in the table), createRecord (insert into the
// target table), aiFill is frontend-only (needs the editor's AI
// field machinery) and logs an explicit skip here.

function pad(n) {
  return String(n).padStart(2, "0");
}

function todayKey(d) {
  return d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate());
}

function isDue(rule, now) {
  if (!rule.enabled || rule.trigger !== "schedule") return false;
  const time = rule.scheduleTime || "09:00";
  const parts = time.split(":");
  const hh = Number(parts[0]) || 0;
  const mm = Number(parts[1]) || 0;
  if (rule.scheduleFreq === "weekly" && now.getDay() !== (rule.scheduleDay ?? 1)) {
    return false;
  }
  if (now.getHours() < hh || (now.getHours() === hh && now.getMinutes() < mm)) {
    return false;
  }
  // Already ran today (local date of lastRunAt)?
  if (rule.lastRunAt) {
    const last = new Date(rule.lastRunAt);
    if (!isNaN(last) && todayKey(last) === todayKey(now)) return false;
  }
  return true;
}

function displayValue(table, field, record) {
  const v = record.values ? record.values[field.id] : undefined;
  if (v === undefined || v === null || v === "") return "";
  if (field.type === "select" && field.options) {
    const opt = field.options.find((o) => o.id === v);
    return opt ? opt.label : String(v);
  }
  if (field.type === "multiSelect" && Array.isArray(v) && field.options) {
    return v
      .map((id) => {
        const opt = field.options.find((o) => o.id === id);
        return opt ? opt.label : id;
      })
      .join("、");
  }
  if (field.type === "checkbox") return v ? "是" : "否";
  if (Array.isArray(v)) return v.join("、");
  return String(v);
}

function tableSummary(table) {
  const primary =
    table.fields.find((f) => f.isPrimary) || table.fields[0];
  const rows = (table.records || []).slice(0, 12).map((r) =>
    primary ? displayValue(table, primary, r) || r.id : r.id
  );
  return {
    stats: `数据表「${table.name}」共 ${(table.records || []).length} 条记录，${table.fields.length} 个字段。`,
    rows,
  };
}

function logRule(rule, ok, message) {
  const at = new Date().toISOString();
  rule.lastRunAt = at;
  rule.lastResult = message;
  rule.runCount = (rule.runCount || 0) + 1;
  rule.logs = [{ at, ok, message }].concat(rule.logs || []).slice(0, 20);
}

function resolveFieldValue(field, raw) {
  if (field.type === "select" && field.options) {
    const opt = field.options.find((o) => o.label === raw || o.id === raw);
    return opt ? opt.id : raw;
  }
  if (field.type === "checkbox") return /^(true|是|1|yes)$/i.test(String(raw || ""));
  if (field.type === "number" || field.type === "progress") return Number(raw) || 0;
  return raw || "";
}

function runRule(baseDoc, rule) {
  const table = (baseDoc.tables || []).find((t) => t.id === rule.tableId);
  if (!table) {
    logRule(rule, false, "数据表不存在，跳过");
    return;
  }
  try {
    if (rule.action === "webhook" && rule.webhookUrl) {
      const summary = tableSummary(table);
      let digest = "";
      if (rule.autoDigest) {
        try {
          digest = base.ai.chat(
            [
              {
                role: "system",
                content:
                  "你是个人效率助理。基于多维表格统计输出简明中文工作简报，250 字以内。",
              },
              {
                role: "user",
                content:
                  summary.stats + "\n近期记录：\n" + summary.rows.join("\n"),
              },
            ],
            { temperature: 0.35, maxTokens: 600 }
          );
        } catch (e) {
          digest = "";
        }
      }
      const res = base.webhook.trigger(
        rule.webhookUrl,
        {
          event: "bitable.schedule",
          ruleName: rule.name,
          tableName: table.name,
          recordCount: (table.records || []).length,
          stats: summary.stats,
          recentRows: summary.rows,
          digest: digest || undefined,
          timestamp: new Date().toISOString(),
        },
        "bitable.schedule"
      );
      logRule(
        rule,
        !!res.ok,
        res.ok
          ? `定时 Webhook 成功 (${res.status})`
          : `定时 Webhook 失败：${res.message}`
      );
    } else if (rule.action === "email" && rule.emailTo) {
      const summary = tableSummary(table);
      base.mail.send({
        to: rule.emailTo,
        subject: rule.emailSubject || `【多维表格自动化】${rule.name}（${table.name}）`,
        text: [
          `规则「${rule.name}」定时触发。`,
          "",
          summary.stats,
          "",
          "近期记录：",
          ...summary.rows.map((r) => `- ${r}`),
        ].join("\n"),
      });
      logRule(rule, true, `定时邮件已发送至 ${rule.emailTo}`);
    } else if (rule.action === "updateField" && rule.actionFieldId) {
      const field = table.fields.find((f) => f.id === rule.actionFieldId);
      if (!field) {
        logRule(rule, false, "目标字段不存在，跳过");
        return;
      }
      const value = resolveFieldValue(field, rule.actionValue);
      const now = new Date().toISOString();
      let n = 0;
      for (const r of table.records || []) {
        r.values = r.values || {};
        r.values[field.id] = value;
        r.updatedAt = now;
        n++;
      }
      logRule(rule, true, `定时更新「${field.name}」共 ${n} 条记录`);
    } else if (rule.action === "createRecord") {
      const target =
        (baseDoc.tables || []).find((t) => t.id === rule.targetTableId) || table;
      const primary = target.fields.find((f) => f.isPrimary) || target.fields[0];
      if (!primary) {
        logRule(rule, false, "目标表无字段，无法新建记录");
        return;
      }
      const now = new Date().toISOString();
      const title = rule.actionValue || "自动化新建记录";
      target.records = target.records || [];
      target.records.push({
        id:
          "rec-" +
          Date.now().toString(36) +
          "-" +
          Math.floor(Math.random() * 1e6).toString(36),
        values: { [primary.id]: title },
        createdAt: now,
        updatedAt: now,
      });
      logRule(rule, true, `定时在「${target.name}」新建记录「${title}」`);
    } else if (rule.action === "aiFill") {
      logRule(rule, false, "AI 字段填充需在打开多维表格时执行，定时跳过");
    } else {
      logRule(rule, false, "规则配置不完整，跳过");
    }
  } catch (e) {
    logRule(rule, false, "执行失败：" + (e && e.message ? e.message : String(e)));
  }
}

base.schedule("automationTick", (payload) => {
  const now = new Date();
  // payload.forceRuleId lets verification / manual runs fire one
  // rule immediately regardless of its schedule.
  const forceRuleId = payload && payload.forceRuleId;
  let ran = 0;
  for (const doc of base.collection("bases").list()) {
    const rules = doc.automations || [];
    let dirty = false;
    for (const rule of rules) {
      if (forceRuleId ? rule.id === forceRuleId : isDue(rule, now)) {
        runRule(doc, rule);
        dirty = true;
        ran++;
      }
    }
    if (dirty) {
      doc.updatedAt = new Date().toISOString();
      base.collection("bases").put(doc.id, doc);
    }
  }
  if (ran > 0) base.log("automationTick ran", String(ran), "rule(s)");
  return { ran };
});
