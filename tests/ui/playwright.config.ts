import { defineConfig } from "@playwright/test";

// 管理面 SDUI 冒烟：单个服务端实例、单 worker（用例共享一份数据库）。
// 用例见 sdui.spec.ts；需要临时换端口时用 FRL_UI_SDUI_PORT。
export default defineConfig({
  testDir: ".",
  timeout: 90_000,
  expect: { timeout: 10_000 },
  workers: 1,
  fullyParallel: false,
  reporter: [["list"]],
  use: {
    baseURL: `http://127.0.0.1:${process.env.FRL_UI_SDUI_PORT || "18088"}`,
    trace: "retain-on-failure",
  },
});
