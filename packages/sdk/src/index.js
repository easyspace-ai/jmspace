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
//   const settings = await base.kv.get("settings");

export function createClient({ baseUrl = "http://127.0.0.1:8787", project, token } = {}) {
  const authToken = token ?? globalThis.__JM_APP__?.token;
  if (!project) throw new Error("createClient: project is required");
  const root = `${baseUrl.replace(/\/$/, "")}/api/projects/${encodeURIComponent(project)}`;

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
    files: {
      async upload(name, dataUrl) {
        return request(`/files`, {
          method: "POST",
          body: JSON.stringify({ name, data: dataUrl }),
        });
      },
    },
  };
}
