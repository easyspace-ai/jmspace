// @jmspace/sdk — minimal client for the jm-daemon backend.
//
// Apps only ever depend on this contract, never on daemon or shell
// internals, so the same app runs in the desktop shell, in a plain
// browser against a server-deployed daemon, or in headless workers.
//
//   import { createClient } from "@jmspace/sdk";
//   const base = createClient({ project: "crm" });
// Auth: pass { token } explicitly (master token for server-side /
// admin use), or omit it inside a daemon-hosted app page where the
// daemon injects window.__JM_APP__.token automatically.
//   await base.kv.set("settings", { theme: "dark" });
//   await base.tasks.create({ name: "hourly-stats", kind: "function",
//     schedule: { interval_secs: 3600 }, params: { function: "stats" } });
// Tasks: scheduled function/crawl jobs (manifest permission
// "tasks"); cron is 5-field UTC, or use interval_secs.
//   const settings = await base.kv.get("settings");
//   const reply = await base.ai.chat([{ role: "user", content: "你好" }]);
// AI: the model + API key live in the daemon config, never in the
// app. The app manifest must declare the "ai.chat" permission.

export function createClient({ baseUrl = "http://127.0.0.1:8787", project, token } = {}) {
  const authToken = token ?? globalThis.__JM_APP__?.token;
  if (!project) throw new Error("createClient: project is required");
  const origin = baseUrl.replace(/\/$/, "");
  const root = `${origin}/api/projects/${encodeURIComponent(project)}`;

  async function request(path, options = {}) {
    const res = await fetch(`${root}${path}`, {
      ...options,
      headers: {
        "content-type": "application/json",
        ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
      },
    });
    if (res.status === 404) return null;
    if (!res.ok) throw new Error(`jm-daemon ${res.status}: ${await res.text()}`);
    return res.status === 204 ? null : res.json();
  }

  return {
    project,
    async health() {
      const res = await fetch(`${baseUrl.replace(/\/$/, "")}/health`);
      if (!res.ok) throw new Error(`jm-daemon health ${res.status}`);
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
      };
    },
    /**
     * Call one of the app's backend functions
     * (apps/<id>/functions/*.js, manifest permission "functions").
     *   await base.fn("/stats")
     *   await base.fn("/inbound/base-1", { method: "POST", body: { values: {...} } })
     * Returns the parsed JSON body (or text); throws with the
     * daemon's explicit error on non-2xx.
     */
    async fn(path, { method = "GET", body, headers = {} } = {}) {
      const clean = path.startsWith("/") ? path : `/${path}`;
      const res = await fetch(`${root}/fn${clean}`, {
        method,
        headers: {
          "content-type": "application/json",
          ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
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
        throw new Error((data && data.error) || `jm-daemon fn ${res.status}: ${text}`);
      }
      return data;
    },
    /**
     * Scheduled jobs (task engine). Kinds: "function" invokes a
     * base.schedule(name, handler) handler from functions/*.js;
     * "crawl" fetches params.url via the headless layer into a
     * collection. Schedule: { cron: "0 9 * * 1-5" } (UTC) or
     * { interval_secs: 3600 }. Missed runs are skipped, not replayed.
     */
    tasks: {
      async create(job) {
        return request(`/jobs`, { method: "POST", body: JSON.stringify(job) });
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
    ai: {
      /** {configured, model, base_url_origin, has_api_key, provider_hint} */
      async status() {
        const res = await fetch(`${origin}/api/ai/status`, {
          headers: authToken ? { authorization: `Bearer ${authToken}` } : {},
        });
        if (!res.ok) throw new Error(`jm-daemon ai status ${res.status}: ${await res.text()}`);
        return res.json();
      },
      /**
       * Chat completion via the daemon AI gateway.
       * messages: [{role: "system"|"user"|"assistant", content}]
       * Returns the reply text. Throws with the daemon's explicit
       * error when the model is not configured (503) or the app
       * lacks the ai.chat permission (403).
       */
      async chat(messages, { temperature, maxTokens } = {}) {
        const res = await fetch(`${origin}/api/ai/chat`, {
          method: "POST",
          headers: {
            "content-type": "application/json",
            ...(authToken ? { authorization: `Bearer ${authToken}` } : {}),
          },
          body: JSON.stringify({
            messages,
            ...(temperature !== undefined ? { temperature } : {}),
            ...(maxTokens !== undefined ? { max_tokens: maxTokens } : {}),
          }),
        });
        if (!res.ok) {
          const data = await res.json().catch(() => ({}));
          throw new Error(data.error || `jm-daemon ai chat ${res.status}`);
        }
        return (await res.json()).content;
      },
    },
  };
}
