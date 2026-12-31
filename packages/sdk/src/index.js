// @jmspace/sdk — minimal client for the jm-daemon backend.
//
// Apps only ever depend on this contract, never on daemon or shell
// internals, so the same app runs in the desktop shell, in a plain
// browser against a server-deployed daemon, or in headless workers.
//
//   import { createClient } from "@jmspace/sdk";
//   const base = createClient({ project: "crm" });
//   await base.kv.set("settings", { theme: "dark" });
//   const settings = await base.kv.get("settings");

export function createClient({ baseUrl = "http://127.0.0.1:8787", project } = {}) {
  if (!project) throw new Error("createClient: project is required");
  const root = `${baseUrl.replace(/\/$/, "")}/api/projects/${encodeURIComponent(project)}`;

  async function request(path, options = {}) {
    const res = await fetch(`${root}${path}`, {
      headers: { "content-type": "application/json" },
      ...options,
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
  };
}
