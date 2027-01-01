// Bitable backend functions, executed by jm-daemon in the QuickJS
// sandbox (manifest permission "functions"). Routes mount under
// /api/projects/bitable/fn/<path> and require a capability token
// (the app token injected into the page, or the master token).
//
//   GET  /fn/stats              -> per-base table/record counts
//   GET  /fn/whoami             -> current end user (base.user)
//   schedule statsSnapshot      -> hourly (manifest `schedules`):
//                                  same counts, snapshotted to
//                                  KV `stats:latest` by the task
//                                  engine (permission `tasks`)
//   POST /fn/inbound/:baseId    -> append one record (webhook-style
//                                  inbound; header x-inbound-token
//                                  must match the base's inboundToken)
//
// Capability APIs are synchronous. Data access is limited to this
// app's own project and re-checked against manifest permissions
// (data.collections here).

// Shared logic lives in functions/lib/ (relative import; the
// daemon loader confines it to this app's functions/ dir).
import { computeStats } from "./lib/stats-lib.js";

base.route("GET", "/stats", (req) => computeStats());

// base.user is the logged-in end user {id, email, role} when the
// project has require_auth on (or a session was presented), else
// null. Per-user authorization inside functions checks this.
base.route("GET", "/whoami", (req) => ({ user: base.user }));

// Task-engine handler: manifest declares `stats-snapshot`
// (interval 3600s) pointing here. Runs in the same sandbox;
// writes need the data.kv / data.collections permissions.
base.schedule("statsSnapshot", (payload) => {
  const stats = computeStats();
  const snapshot = {
    at: new Date().toISOString(),
    bases: stats.bases,
    tables: stats.tables,
    records: stats.records,
  };
  base.kv.set("stats:latest", snapshot);
  base.log("stats snapshot", JSON.stringify(snapshot));
  return snapshot;
});

base.route("POST", "/inbound/:baseId", (req) => {
  const doc = base.collection("bases").get(req.params.baseId);
  if (!doc) return { status: 404, body: { error: "base not found" } };
  // Inbound writes need the per-base token (set in the app UI);
  // a base without one has inbound disabled.
  const token = req.headers["x-inbound-token"] || "";
  if (!doc.inboundToken || token !== doc.inboundToken) {
    return { status: 403, body: { error: "invalid inbound token" } };
  }
  const body = req.body || {};
  const values = body.values && typeof body.values === "object" ? body.values : {};
  const table =
    (doc.tables || []).find((t) => t.id === body.tableId) || (doc.tables || [])[0];
  if (!table) return { status: 400, body: { error: "base has no tables" } };
  const now = new Date().toISOString();
  const record = {
    id: "rec-" + Date.now().toString(36) + "-" + Math.floor(Math.random() * 1e6).toString(36),
    values,
    comments: [],
    createdAt: now,
    updatedAt: now,
  };
  table.records = table.records || [];
  table.records.push(record);
  doc.updatedAt = now;
  base.collection("bases").put(doc.id, doc);
  base.log("inbound record", record.id, "-> base", doc.id, "table", table.id);
  return { status: 201, body: { ok: true, recordId: record.id, tableId: table.id } };
});
