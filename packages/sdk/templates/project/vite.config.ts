import { defineConfig } from "vite";
// 相对 base：APP 托管在 <app_id>.localhost 或 /apps/<id>/ 下都能加载资源。
export default defineConfig({ base: "./" });
