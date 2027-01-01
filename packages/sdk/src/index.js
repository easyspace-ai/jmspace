// @jmspace/sdk — minimal client for the jm-daemon backend.
//
// Apps only ever depend on this contract, never on daemon or shell
// internals, so the same app runs in the desktop shell, in a plain
// browser against a server-deployed daemon, or in headless workers.
//
//   import { createClient } from "@jmspace/sdk";
//   const base = createClient({ project: "crm" });
// Auth: pass { token } explicitly, or omit it inside a
// daemon-hosted app page where the daemon injects
// window.__JM_APP__.token automatically.
// Server-side callers should use a project API key instead of the
// master token: create one in the Console (API Keys page, scope
// subset + optional expiry, plaintext shown once), then
//   const base = createClient({ baseUrl, project: "crm",
//     token: process.env.JM_API_KEY }); // "jm_key_…"
// The key is bound to that project and its scopes (403 outside),
// bypasses the project's require_auth user gate (machine
// credential), and can be revoked instantly in the Console.
// Never ship an API key in browser code — it is a server secret.
//   await base.kv.set("settings", { theme: "dark" });
//   await base.tasks.create({ name: "hourly-stats", kind: "function",
//     schedule: { interval_secs: 3600 }, params: { function: "stats" } });
// Tasks: scheduled function/crawl jobs (manifest permission
// "tasks"); cron is 5-field in schedule.timezone (IANA, default
// daemon system timezone), or use interval_secs. Failed runs
// retry with exponential backoff when max_retries > 0; each
// attempt is bounded by timeout_secs (default 300).
//   const settings = await base.kv.get("settings");
//   const reply = await base.ai.chat([{ role: "user", content: "你好" }]);
//   await base.ai.chatStream(msgs, { onDelta: (t) => render(t) });
// AI: the model + API key live in the daemon config, never in the
// app. The app manifest must declare the "ai.chat" permission.
// End-user auth (per project): when the project has require_auth
// on (manifest flag or Console switch), data/fn/ai calls also need
// a logged-in user. In a browser the daemon sets an HttpOnly
// session cookie on login/register and fetch sends it same-origin;
// the returned session_token is kept in memory here and sent as
// X-JM-User-Session for non-browser use. Do not persist it.
//   await base.auth.register("a@example.com", "password123");
//   const me = await base.auth.me(); // {id, email, role} or null
// Realtime: SSE change stream for this project (document/KV
// events, permission-filtered). Reconnects with Last-Event-ID
// replay; onResync fires when the replay window was missed and
// state must be refetched. Own writes are tagged with a client
// id and filtered out unless includeSelf is set.
//   const sub = base.realtime.subscribe({
//     collections: ["customers"],
//     onEvent: (ev) => console.log(ev.kind, ev.doc_id),
//     onResync: () => reload(),
//   });
//   sub.close();
// Field query + full-text search on collections:
//   const { documents, count } = await base.collection("customers").query({
//     where: [{ field: "addr.city", op: "eq", value: "上海" },
//             { field: "amount", op: "gte", value: 100 }],
//     orderBy: [{ field: "amount", dir: "desc" }], limit: 50, offset: 0 });
//   ops: eq/ne/gt/gte/lt/lte/contains/in; dotted paths nest,
//   numeric segments index arrays; count = total matches.
//   const hits = await base.collection("customers").search("老客户");
// Messaging (manifest permissions "webhooks" / "mail.send"):
//   await base.webhooks.create({ url: "https://example.com/hook",
//     events: ["document.created", "task.failed"] });
//     -> {webhook: {..., secret}} secret shown once; deliveries are
//     HMAC-SHA256 signed (X-JM-Signature), retried with backoff,
//     SSRF-checked (private targets only via Console).
//   await base.webhooks.trigger(url, { any: "payload" });
//     one-off automation notification, same pipeline.
//   await base.mail.send({ to: "a@example.com",
//     subject: "你好 {{name}}", text: "...", vars: { name: "张三" } });
//     SMTP lives in the daemon (Console「消息」页); unconfigured
//     throws with code mail_not_configured in the message.
//   FTS5 trigram substring search over all string values
//   (Chinese + partial Latin words; <3-char terms scan).

/**
 * Every SDK failure throws JmError (network failures surface as
 * the underlying TypeError from fetch). `status` is the HTTP
 * status, `code` the daemon's machine-readable error code when
 * present (e.g. "mail_not_configured"), `body` the parsed error
 * payload when JSON.
 */
export class JmError extends Error {
  constructor(message, { status = 0, code, body } = {}) {
    super(message);
    this.name = "JmError";
    this.status = status;
    this.code = code;
    this.body = body;
  }
}

async function toJmError(res, prefix) {
  const text = await res.text();
  let data = null;
  try { data = text ? JSON.parse(text) : null; } catch { /* plain text */ }
  return new JmError(
    (data && data.error) || `${prefix} ${res.status}: ${text}`,
    { status: res.status, code: data?.code, body: data ?? text }
  );
}

export function createClient({ baseUrl = "http://127.0.0.1:8787", project, token } = {}) {
  const authToken = token ?? globalThis.__JM_APP__?.token;
  // Tags this client's writes so realtime can suppress its echo.
  const clientId =
    "sdk-" +
    (globalThis.crypto?.randomUUID?.() ??
      Math.random().toString(36).slice(2) + Date.now().toString(36));
  // End-user session (see base.auth below). Memory only.
  let userSession = null;
  const sessionHeaders = () =>
    userSession ? { "x-jm-user-session": userSession } : {};
  if (!project) throw new Error("createClient: project is required");
  const origin = baseUrl.replace(/\/$/, "");
  const root = `${origin}/api/projects/${encodeURIComponent(project)}`;

  async function request(path, options = {}) {
    const res = await fetch(`${root}${path}`, {
      credentials: "same-origin",
      ...options,
      headers: {
        "content-type": "application/json",
        ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
        "x-jm-client-id": clientId,
        ...sessionHeaders(),
      },
    });
    if (res.status === 404) return null;
    if (!res.ok) throw await toJmError(res, "jm-daemon");
    return res.status === 204 ? null : res.json();
  }

  return {
    project,
    async health() {
      const res = await fetch(`${baseUrl.replace(/\/$/, "")}/health`);
      if (!res.ok) throw await toJmError(res, "jm-daemon health");
      return res.json();
    },
    kv: {
      async get(key) {
        const entry = await request(`/kv/${encodeURIComponent(key)}`);
        return entry ? entry.value : null;
      },
      async set(key, value) {
        const entry = await request(`/kv/${encodeURIComponent(key)}`, {
          method: "PUT",
          body: JSON.stringify({ value }),
        });
        return entry.value;
      },
      async delete(key) {
        return (await request(`/kv/${encodeURIComponent(key)}`, { method: "DELETE" })) === null;
      },
      async keys() {
        return (await request(`/kv`)).keys;
      },
    },
    collection(name) {
      const base = `/collections/${encodeURIComponent(name)}`;
      return {
        async list() {
          return (await request(base)).documents;
        },
        async get(id) {
          const entry = await request(`${base}/${encodeURIComponent(id)}`);
          return entry ? entry.document : null;
        },
        async put(id, document) {
          const entry = await request(`${base}/${encodeURIComponent(id)}`, {
            method: "PUT",
            body: JSON.stringify(document),
          });
          return entry.document;
        },
        async create(document) {
          const entry = await request(base, {
            method: "POST",
            body: JSON.stringify(document),
          });
          return entry.document;
        },
        async delete(id) {
          return (await request(`${base}/${encodeURIComponent(id)}`, { method: "DELETE" })) === null;
        },
        /**
         * Field query. where: [{field, op, value}] (ANDed;
         * op eq/ne/gt/gte/lt/lte/contains/in; field may nest
         * "a.b", numeric segment indexes arrays).
         * orderBy: [{field, dir: "asc"|"desc"}] (missing last).
         * Returns {documents, count, limit, offset}; count is
         * the total match count before paging.
         */
        async query({ where = [], orderBy = [], limit, offset } = {}) {
          return request(`${base}/query`, {
            method: "POST",
            body: JSON.stringify({ where, orderBy, limit, offset }),
          });
        },
        /**
         * Full-text search over every string value in the
         * documents (FTS5 trigram: Chinese substrings and
         * partial Latin words match; multi-term = AND;
         * terms under 3 chars fall back to a substring scan).
         * Returns {documents, count, limit, offset}, bm25-ranked.
         */
        async search(q, { limit, offset } = {}) {
          return request(`${base}/search`, {
            method: "POST",
            body: JSON.stringify({ q, limit, offset }),
          });
        },
      };
    },
    /**
     * Call one of the app's backend functions
     * (apps/<id>/functions/*.js, manifest permission "functions").
     *   await base.fn("/stats")
     *   await base.fn("/inbound/base-1", { method: "POST", body: { values: {...} } })
     * Server-side, entry files may `import` shared modules from
     * functions/lib/*.js (relative imports confined to functions/,
     * cycles rejected, hot-reloaded) and stream outbound HTTP via
     * base.fetchStream(url, { maxBytes }, (text, i) => ...) under
     * the manifest fetch_hosts allowlist.
     * Returns the parsed JSON body (or text); throws with the
     * daemon's explicit error on non-2xx.
     */
    async fn(path, { method = "GET", body, headers = {} } = {}) {
      const clean = path.startsWith("/") ? path : `/${path}`;
      const res = await fetch(`${root}/fn${clean}`, {
        method,
        credentials: "same-origin",
        headers: {
          "content-type": "application/json",
          ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
          ...sessionHeaders(),
          ...headers,
        },
        ...(body !== undefined
          ? { body: typeof body === "string" ? body : JSON.stringify(body) }
          : {}),
      });
      const text = await res.text();
      let data = null;
      try {
        data = text ? JSON.parse(text) : null;
      } catch {
        data = text;
      }
      if (!res.ok) {
        throw new JmError((data && data.error) || `jm-daemon fn ${res.status}: ${text}`,
          { status: res.status, code: data?.code, body: data });
      }
      return data;
    },
    /**
     * Scheduled jobs (task engine). Kinds: "function" invokes a
     * base.schedule(name, handler) handler from functions/*.js;
     * "crawl" fetches params.url via the headless layer into a
     * collection. Schedule: { cron: "0 9 * * 1-5",
     * timezone: "Asia/Shanghai" } (IANA; omitted = daemon system
     * timezone; DST gaps skipped, repeated hour fires once) or
     * { interval_secs: 3600 }. Job options: max_retries (0-10),
     * retry_backoff_secs (first delay, doubling, cap 3600),
     * timeout_secs (per attempt, default 300), enabled.
     * Missed runs are skipped, not replayed; a job never overlaps
     * itself; global concurrency cap JM_MAX_CONCURRENT_JOBS
     * (default 4) defers due jobs and 429s manual runs.
     * Run records carry `attempt` (1-based) per try.
     */
    tasks: {
      async create(job) {
        return request(`/jobs`, { method: "POST", body: JSON.stringify(job) });
      },
      /** Partial update: { name?, kind?, schedule?, params?,
       * enabled?, max_retries?, retry_backoff_secs?, timeout_secs? }.
       * Manifest-declared jobs only accept { enabled }. */
      async update(id, patch) {
        return request(`/jobs/${encodeURIComponent(id)}`, {
          method: "PUT", body: JSON.stringify(patch),
        });
      },
      /** Next fire times for a schedule without saving it:
       * { timezone, next_runs: [unix secs] }. */
      async preview(schedule, count = 5) {
        return request(`/jobs/preview`, {
          method: "POST", body: JSON.stringify({ schedule, count }),
        });
      },
      async list() {
        return (await request(`/jobs`)).jobs;
      },
      async get(id) {
        return request(`/jobs/${encodeURIComponent(id)}`);
      },
      async delete(id) {
        return (await request(`/jobs/${encodeURIComponent(id)}`, { method: "DELETE" })) === null;
      },
      /** Run now; resolves with the finished run record. */
      async run(id) {
        return request(`/jobs/${encodeURIComponent(id)}/run`, { method: "POST" });
      },
      async runs(id, limit = 20) {
        return (await request(`/jobs/${encodeURIComponent(id)}/runs?limit=${limit}`)).runs;
      },
    },
    files: {
      async upload(name, dataUrl) {
        return request(`/files`, {
          method: "POST",
          body: JSON.stringify({ name, data: dataUrl }),
        });
      },
    },
    /**
     * Per-project end-user auth. register/login also log in
     * (HttpOnly cookie in browsers; session_token kept in memory
     * here). The project's first user becomes admin.
     */
    auth: {
      async _call(path, { method = "POST", body } = {}) {
        const res = await fetch(`${root}/auth${path}`, {
          method,
          credentials: "same-origin",
          headers: {
            "content-type": "application/json",
            ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
            ...sessionHeaders(),
          },
          ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          throw new JmError(data.error || `jm-daemon auth ${res.status}`,
            { status: res.status, code: data.code, body: data });
        }
        return data;
      },
      /** {require_auth, registration, verify_policy, mail_configured,
       *  oauth_providers: [{id, label, start_url}]} — only enabled,
       *  configured providers are listed. */
      async config() {
        return this._call("/config", { method: "GET" });
      },
      /** inviteCode required when registration policy is "invite".
       *  When verify_policy is "required" (and SMTP configured)
       *  the result has email_verification_required and no
       *  session until the emailed link is clicked. */
      async register(email, password, inviteCode) {
        const data = await this._call("/register", {
          body: { email, password, ...(inviteCode ? { invite_code: inviteCode } : {}) },
        });
        userSession = data.session_token || null;
        return data;
      },
      /** Consume an email-verification token (from the mail link). */
      async verifyEmail(token) {
        return this._call("/verify", { body: { token } });
      },
      /** Uniform response whether or not the account exists. */
      async resendVerification(email) {
        return this._call("/resend-verification", { body: { email } });
      },
      /** Uniform response whether or not the account exists. */
      async requestPasswordReset(email) {
        return this._call("/password-reset/request", { body: { email } });
      },
      /** Consume a reset token; revokes every session. */
      async confirmPasswordReset(token, newPassword) {
        const data = await this._call("/password-reset/confirm", {
          body: { token, new_password: newPassword },
        });
        userSession = null;
        return data;
      },
      /**
       * URL that starts an OAuth login (provider: "github" |
       * "google" | "custom", as listed by config().oauth_providers).
       * Navigate the browser to it; the daemon runs the
       * authorization-code + PKCE flow and redirects back to
       * returnTo (same-site relative path) with the session cookie
       * set. Unconfigured providers have no entry in config().
       */
      oauthUrl(provider, returnTo) {
        const q = returnTo ? `?return_to=${encodeURIComponent(returnTo)}` : "";
        return `${root}/auth/oauth/${encodeURIComponent(provider)}/start${q}`;
      },
      async login(email, password) {
        const data = await this._call("/login", { body: { email, password } });
        userSession = data.session_token;
        return data.user;
      },
      async logout() {
        try {
          await this._call("/logout");
        } finally {
          userSession = null;
        }
      },
      /** Current user {id, email, role}, or null when logged out. */
      async me() {
        try {
          return (await this._call("/me", { method: "GET" })).user;
        } catch (e) {
          if (e.status === 401) return null;
          throw e;
        }
      },
      /** Revokes every session; log in again with the new password. */
      async changePassword(currentPassword, newPassword) {
        const data = await this._call("/password", {
          body: { current_password: currentPassword, new_password: newPassword },
        });
        userSession = null;
        return data;
      },
    },
    /**
     * Outbound webhooks (manifest permission "webhooks").
     * Subscriptions fire on document/kv/user/task events;
     * deliveries are signed, retried and logged daemon-side.
     */
    webhooks: {
      async list() {
        return (await request(`/webhooks`)).webhooks;
      },
      /** {url, events, secret?} -> {webhook} (secret shown once). */
      async create({ url, events, secret } = {}) {
        return request(`/webhooks`, {
          method: "POST",
          body: JSON.stringify({ url, events, secret }),
        });
      },
      async delete(id) {
        return (await request(`/webhooks/${encodeURIComponent(id)}`, {
          method: "DELETE",
        })) === null;
      },
      /** Queue a webhook.test delivery; see deliveries() for outcome. */
      async test(id) {
        return request(`/webhooks/${encodeURIComponent(id)}/test`, {
          method: "POST",
        });
      },
      async deliveries(limit = 50) {
        return (await request(`/webhooks/deliveries?limit=${limit}`)).deliveries;
      },
      /**
       * One-off notification to an arbitrary URL (automation
       * actions), through the same signed/retried/SSRF-checked
       * pipeline. Resolves after the first attempt settles:
       * {ok, status, delivery_id, message}; retries continue
       * in the background on failure.
       */
      async trigger(url, payload, { event, secret } = {}) {
        return request(`/webhooks/trigger`, {
          method: "POST",
          body: JSON.stringify({ url, payload, event, secret }),
        });
      },
    },
    /**
     * Email sending (manifest permission "mail.send"). SMTP is
     * configured in the daemon (Console「消息」页 / JM_SMTP_*),
     * never in the app. {{var}} placeholders in subject/text/html
     * fill from vars; a missing var is an explicit error.
     */
    mail: {
      async status() {
        return request(`/mail/status`);
      },
      /** {to, subject, text?, html?, vars?} -> {ok, id, status} */
      async send({ to, subject, text, html, vars } = {}) {
        return request(`/mail/send`, {
          method: "POST",
          body: JSON.stringify({ to, subject, text, html, vars }),
        });
      },
      async logs(limit = 50) {
        return (await request(`/mail/logs?limit=${limit}`)).logs;
      },
    },
    /**
     * Project backups (manifest permission "data.backup", or the
     * master token server-side). A backup is one .jmbak package:
     * DB snapshot + attachment files + checksum manifest.
     * Restore verifies the package, snapshots current state first
     * (reason "pre-restore"), then swaps atomically. On
     * require_auth projects restore/delete need an admin user.
     */
    backup: {
      async list() {
        return (await request(`/backups`)).backups;
      },
      async create({ label = "", reason = "manual" } = {}) {
        return request(`/backups`, {
          method: "POST",
          body: JSON.stringify({ label, reason }),
        });
      },
      async restore(id) {
        return request(`/backups/${encodeURIComponent(id)}/restore`, {
          method: "POST",
        });
      },
      async delete(id) {
        return (await request(`/backups/${encodeURIComponent(id)}`, {
          method: "DELETE",
        })) === null;
      },
      /** Raw .jmbak bytes (ArrayBuffer) for export. */
      async download(id) {
        const res = await fetch(
          `${root}/backups/${encodeURIComponent(id)}/download`,
          {
            credentials: "same-origin",
            headers: {
              ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
              ...sessionHeaders(),
            },
          }
        );
        if (!res.ok) throw await toJmError(res, "jm-daemon backup download");
        return res.arrayBuffer();
      },
      /** Import a .jmbak package (ArrayBuffer/Uint8Array/Blob). */
      async importPackage(bytes) {
        const res = await fetch(`${root}/backups/import`, {
          method: "POST",
          credentials: "same-origin",
          headers: {
            "content-type": "application/octet-stream",
            ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
            ...sessionHeaders(),
          },
          body: bytes,
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new JmError(data.error || `jm-daemon backup import ${res.status}`,
          { status: res.status, code: data.code, body: data });
        return data;
      },
      async schedule() {
        return request(`/backups/schedule`);
      },
      async setSchedule({ enabled, intervalSecs, keep }) {
        return request(`/backups/schedule`, {
          method: "PUT",
          body: JSON.stringify({
            enabled,
            interval_secs: intervalSecs,
            keep,
          }),
        });
      },
    },
    /**
     * Realtime change stream (SSE). Options:
     *   collections: string[] filter (omit = all; include "kv"
     *     to also receive KV events under a filter)
     *   onEvent(ev): {id, kind, project, collection?, doc_id?,
     *     document?, origin?, ts_ms} — kind is document.created /
     *     document.updated / document.deleted / kv.set /
     *     kv.deleted / project.restored
     *   onResync(): replay window missed (or project restored);
     *     refetch state instead of trusting incremental events
     *   onError(err): terminal auth failure (401/403); transient
     *     drops reconnect automatically with Last-Event-ID
     *   includeSelf: also deliver this client's own writes
     * Returns { close() }.
     */
    realtime: {
      subscribe({ collections, onEvent, onResync, onError, includeSelf = false } = {}) {
        let closed = false;
        let lastId = null;
        let controller = null;
        const qs = collections?.length
          ? `?collections=${collections.map(encodeURIComponent).join(",")}`
          : "";
        const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
        (async () => {
          let backoff = 500;
          while (!closed) {
            try {
              controller = new AbortController();
              const res = await fetch(`${root}/realtime${qs}`, {
                credentials: "same-origin",
                signal: controller.signal,
                headers: {
                  accept: "text/event-stream",
                  ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
                  ...(lastId !== null ? { "last-event-id": String(lastId) } : {}),
                  ...sessionHeaders(),
                },
              });
              if (res.status === 401 || res.status === 403) {
                throw Object.assign(
                  new JmError(`jm-daemon realtime ${res.status}`, { status: res.status }),
                  { terminal: true }
                );
              }
              if (!res.ok || !res.body) {
                throw new JmError(`jm-daemon realtime ${res.status}`, { status: res.status });
              }
              backoff = 500;
              const reader = res.body.getReader();
              const decoder = new TextDecoder();
              let buffer = "";
              for (;;) {
                const { done, value } = await reader.read();
                if (done) break;
                buffer += decoder.decode(value, { stream: true });
                let idx;
                while ((idx = buffer.indexOf("\n\n")) >= 0) {
                  const frame = buffer.slice(0, idx);
                  buffer = buffer.slice(idx + 2);
                  let event = "message";
                  let data = "";
                  for (const line of frame.split("\n")) {
                    if (line.startsWith("event:")) event = line.slice(6).trim();
                    else if (line.startsWith("data:")) data += line.slice(5).trimStart();
                    else if (line.startsWith("id:")) {
                      const n = Number(line.slice(3).trim());
                      if (Number.isFinite(n)) lastId = n;
                    }
                  }
                  if (!data) continue; // heartbeat / connected comment
                  let parsed = null;
                  try { parsed = JSON.parse(data); } catch { /* keep null */ }
                  if (event === "resync") {
                    onResync?.(parsed);
                  } else if (parsed) {
                    if (!includeSelf && parsed.origin === clientId) continue;
                    if (parsed.kind === "project.restored") onResync?.(parsed);
                    onEvent?.(parsed);
                  }
                }
              }
            } catch (e) {
              if (closed) return;
              if (e.terminal) {
                onError?.(e);
                return;
              }
              // transient: fall through to reconnect
            }
            if (!closed) {
              await sleep(backoff);
              backoff = Math.min(backoff * 2, 10000);
            }
          }
        })();
        return {
          close() {
            closed = true;
            controller?.abort();
          },
        };
      },
    },
    ai: {
      /** {configured, model, base_url_origin, has_api_key, provider_hint} */
      async status() {
        const res = await fetch(`${origin}/api/ai/status`, {
          credentials: "same-origin",
          headers: {
            ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
            ...sessionHeaders(),
          },
        });
        if (!res.ok) throw await toJmError(res, "jm-daemon ai status");
        return res.json();
      },
      /**
       * Chat completion via the daemon AI gateway.
       * messages: [{role: "system"|"user"|"assistant", content}]
       * Returns the reply text. Throws with the daemon's explicit
       * error when the model is not configured (503) or the app
       * lacks the ai.chat permission (403).
       */
      async chat(messages, { temperature, maxTokens, profile } = {}) {
        const res = await fetch(`${origin}/api/ai/chat`, {
          method: "POST",
          credentials: "same-origin",
          headers: {
            "content-type": "application/json",
            ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
            ...sessionHeaders(),
          },
          body: JSON.stringify({
            messages,
            ...(temperature !== undefined ? { temperature } : {}),
            ...(maxTokens !== undefined ? { max_tokens: maxTokens } : {}),
            ...(profile !== undefined ? { profile } : {}),
          }),
        });
        if (!res.ok) {
          const data = await res.json().catch(() => ({}));
          throw new JmError(data.error || `jm-daemon ai chat ${res.status}`,
            { status: res.status, code: data.code, body: data });
        }
        return (await res.json()).content;
      },
      /**
       * Streaming chat via POST /api/ai/chat/stream (SSE).
       * onDelta(text) fires per model chunk as it arrives;
       * resolves with {content, model, profile, usage}.
       * `profile` selects a named model profile (must be listed
       * in the manifest ai_profiles unless it is the default).
       * Pass an AbortSignal to cancel (also cancels upstream).
       */
      async chatStream(messages, { temperature, maxTokens, profile, onDelta, signal } = {}) {
        const res = await fetch(`${origin}/api/ai/chat/stream`, {
          method: "POST",
          credentials: "same-origin",
          signal,
          headers: {
            "content-type": "application/json",
            accept: "text/event-stream",
            ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
            ...sessionHeaders(),
          },
          body: JSON.stringify({
            messages,
            ...(temperature !== undefined ? { temperature } : {}),
            ...(maxTokens !== undefined ? { max_tokens: maxTokens } : {}),
            ...(profile !== undefined ? { profile } : {}),
          }),
        });
        if (!res.ok || !res.body) {
          const data = await res.json().catch(() => ({}));
          throw new JmError(data.error || `jm-daemon ai chat stream ${res.status}`,
            { status: res.status, code: data.code, body: data });
        }
        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        let content = "";
        let done = null;
        for (;;) {
          const { value, done: eof } = await reader.read();
          if (eof) break;
          buffer += decoder.decode(value, { stream: true });
          let idx;
          while ((idx = buffer.indexOf("\n\n")) >= 0) {
            const frame = buffer.slice(0, idx);
            buffer = buffer.slice(idx + 2);
            let event = "message";
            let data = "";
            for (const line of frame.split("\n")) {
              if (line.startsWith("event:")) event = line.slice(6).trim();
              else if (line.startsWith("data:")) data += line.slice(5).trim();
            }
            if (!data) continue;
            const parsed = JSON.parse(data);
            if (event === "delta") {
              content += parsed.delta || "";
              if (onDelta) onDelta(parsed.delta || "");
            } else if (event === "done") {
              done = parsed;
            } else if (event === "error") {
              throw new JmError(parsed.error || "AI 流式响应错误", { code: parsed.code, body: parsed });
            }
          }
        }
        if (!done) throw new JmError("AI 流式响应未正常结束");
        return {
          content: done.content ?? content,
          model: done.model,
          profile: done.profile,
          usage: done.usage,
        };
      },
    },
  };
}
