import { createClient } from "@jmspace/sdk";

// daemon 托管时 token 由 window.__JM_APP__ 自动注入；
// 本地 vite dev 时把 baseUrl 指向 daemon 并在 Console 建 API Key 填入。
const injected = (window as unknown as { __JM_APP__?: { project: string } }).__JM_APP__;
const base = createClient({ baseUrl: location.origin, project: injected?.project ?? "{{APP_ID}}" });

const el = document.getElementById("app")!;
el.innerHTML = `<h1>{{APP_NAME}}</h1><p id="status">加载中…</p><ul id="list"></ul>
  <input id="text" placeholder="写点什么…"> <button id="add">添加</button>`;

interface Item { id?: string; text: string }
const items = base.collection<Item>("items");

async function render() {
  const docs = await items.list();
  document.getElementById("list")!.innerHTML =
    docs.map((d) => `<li>${d.text.replace(/</g, "&lt;")}</li>`).join("") || "<li>（空）</li>";
  const hello = await base.fn<{ message: string }>("/hello");
  document.getElementById("status")!.textContent = hello.message;
}
document.getElementById("add")!.onclick = async () => {
  const input = document.getElementById("text") as HTMLInputElement;
  if (!input.value.trim()) return;
  await items.create({ text: input.value.trim() });
  input.value = "";
  render();
};
render();
