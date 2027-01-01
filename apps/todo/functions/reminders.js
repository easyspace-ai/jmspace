// Todo backend functions, executed by jm-daemon in the QuickJS
// sandbox (manifest permission "functions").
//
//   schedule reminderCheck -> manifest `schedules` runs this every
//     5 minutes (permission "tasks"). It scans open tasks whose due
//     date is today or past and that opted into reminders
//     (`remind: true`), and for each one not yet reminded for that
//     due date writes a document into the `reminders` collection
//     and stamps `reminded_for` on the task (idempotent per due
//     date, so re-runs and daemon restarts never double-remind).
//     Writing the reminder document emits the daemon's
//     `document.created` webhook event, so a webhook subscription
//     (permission "webhooks", configured in the app's reminder
//     settings or the Console) receives due reminders without any
//     extra plumbing. If KV `settings.reminder_email` is set, a
//     summary mail is sent too (permission "mail.send"; SMTP must
//     be configured in the Console — failures are logged, never
//     fail the job).
//   GET /fn/reminders -> unread reminder count + latest reminders,
//     for external tools; the app itself reads the collection.
//
// Dates compare as local YYYY-MM-DD strings. The sandbox clock is
// the daemon host clock; due dates are date-only, so a reminder
// fires on the first check on/after the due date.

function todayStr() {
  const d = new Date();
  const pad = (n) => (n < 10 ? "0" : "") + n;
  return d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate());
}

function checkReminders() {
  const today = todayStr();
  const tasks = base.collection("tasks").list();
  const fired = [];
  for (const t of tasks) {
    if (!t || t.done || !t.remind || !t.due) continue;
    if (t.due > today) continue;
    if (t.reminded_for === t.due) continue;
    const reminder = {
      id: "rem-" + t.id + "-" + t.due,
      task_id: t.id,
      title: t.title || "",
      due: t.due,
      list: t.list || null,
      overdue: t.due < today,
      at: Date.now(),
      read: false,
    };
    base.collection("reminders").put(reminder.id, reminder);
    t.reminded_for = t.due;
    t.updated_at = Date.now();
    base.collection("tasks").put(t.id, t);
    fired.push(reminder);
    base.log("reminder fired", t.title, "due", t.due);
  }
  if (fired.length) {
    let email = null;
    try {
      const settings = base.kv.get("settings");
      if (settings && settings.reminder_email) email = settings.reminder_email;
    } catch (e) {
      base.log("reminder settings read failed", String(e));
    }
    if (email) {
      try {
        base.mail.send({
          to: email,
          subject: "待办提醒：" + fired.length + " 个任务到期",
          text: fired
            .map((r) => "- " + r.title + "（截止 " + r.due + (r.overdue ? "，已逾期" : "") + "）")
            .join("\n"),
        });
        base.log("reminder mail sent to", email);
      } catch (e) {
        // SMTP unconfigured etc.: the reminder documents and
        // webhook deliveries already happened; mail is optional.
        base.log("reminder mail skipped", String(e));
      }
    }
  }
  return { checked_at: new Date().toISOString(), today, fired: fired.length, reminders: fired };
}

base.schedule("reminderCheck", () => checkReminders());

base.route("GET", "/reminders", () => {
  const all = base.collection("reminders").list();
  const unread = all.filter((r) => r && !r.read);
  return { unread: unread.length, reminders: unread.slice(-20) };
});

// Manual trigger (app "立即检查提醒" button / tests): same scan,
// on demand instead of waiting for the 5-minute schedule.
base.route("POST", "/reminders/check", () => checkReminders());
