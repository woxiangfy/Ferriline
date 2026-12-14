import { test, expect } from "@playwright/test";
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";

// 管理面 UI 冒烟：登录 → 新建客户端（拿一次性接入码）→ 新建隧道 → 列表出现 → 删除隧道与客户端。
// 只依赖已构建的 target/debug/frl，数据库与日志都放在系统临时目录，跑完删除（零污染，AGENTS.md 4.3）。

const PORT = Number(process.env.FRL_UI_PORT || "18087");
const PASSWORD = "e2e-Passw0rd";
const ROOT = path.resolve(__dirname, "../..");
const EXE = process.platform === "win32" ? ".exe" : "";
const FRL = path.join(ROOT, "target", "debug", `frl${EXE}`);

let workDir: string;
let server: ChildProcess | undefined;

async function waitReady(): Promise<void> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${PORT}/healthz`);
      if (res.status === 200) return;
    } catch {
      // 连接尚未就绪
    }
    await new Promise((resolve) => setTimeout(resolve, 300));
  }
  throw new Error("服务端未在 30s 内就绪");
}

test.beforeAll(async () => {
  workDir = mkdtempSync(path.join(tmpdir(), "frl-ui-"));
  const config = path.join(workDir, "frl.toml");
  writeFileSync(
    config,
    `data_dir = "data"\n\n[admin]\nbind = "127.0.0.1:${PORT}"\npath = "/"\n\n[log]\nlevel = "info"\n`,
  );
  // 管理面登录要口令；CLI 直接写库，必须在服务端启动前设好
  execFileSync(FRL, ["--config", config, "admin", "set-password", "--password", PASSWORD], {
    cwd: workDir,
    stdio: "inherit",
  });
  server = spawn(FRL, ["--config", config, "server"], {
    cwd: workDir,
    // stdout 直接丢弃，避免管道缓冲区写满把服务端卡住；stderr 转发便于失败排查
    stdio: ["ignore", "ignore", "pipe"],
  });
  server.stderr?.on("data", (chunk) => process.stderr.write(chunk));
  await waitReady();
});

test.afterAll(async () => {
  if (server) {
    server.kill();
    await new Promise((resolve) => setTimeout(resolve, 500));
    server.kill("SIGKILL");
  }
  if (workDir) rmSync(workDir, { recursive: true, force: true });
});

test("登录 → 建客户端 → 建隧道 → 列表出现 → 删除", async ({ page }) => {
  // 本段验的是经典页（`[admin] ui` 默认已是 sdui，`/` 交给新外壳）：直达 /legacy，
  // 不经 `/` 的话会被 SDUI 外壳弹到 /legacy?next=1、登录后又被送回 `/`，流程断在半路
  await page.goto("/legacy");
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.locator("#tabs")).toContainText("客户端");

  // 新建客户端：弹窗创建后原地展示一次性接入码
  await page.goto("/legacy#/clients");
  await page.click("#client-new");
  await page.fill('input[name="name"]', "ui-a");
  await page.getByRole("button", { name: "创建并生成接入码" }).click();
  await expect(page.getByText("只展示这一次")).toBeVisible();
  const invite = (await page.locator(".invite code").first().innerText()).trim();
  expect(invite.startsWith("frl1://")).toBeTruthy();
  await page.getByRole("button", { name: "完成" }).click();
  await expect(page.locator("tbody")).toContainText("ui-a");

  // 新建隧道：客户端选 ui-a，公网端口固定，便于断言
  await page.goto("/legacy#/tunnels");
  await page.click("#tunnel-new");
  await page.locator('select[name="client_id"]').selectOption({ label: "ui-a" });
  await page.fill('input[name="name"]', "ui-t1");
  await page.fill('input[name="target_port"]', "19041");
  await page.fill('input[name="public_port"]', "10041");
  await page.getByRole("button", { name: "创建隧道" }).click();
  await expect(page.locator("tbody")).toContainText("ui-t1");

  // 删除隧道：详情抽屉 → 删除隧道 → 确认
  await page.locator("tr", { hasText: "ui-t1" }).getByRole("button", { name: "详情" }).click();
  await page.getByRole("button", { name: "删除隧道" }).click();
  await page.getByRole("button", { name: "删除", exact: true }).click();
  await expect(page.locator("tbody")).not.toContainText("ui-t1");

  // 删除客户端：详情抽屉 → 删除客户端 → 确认
  await page.goto("/legacy#/clients");
  await page.locator("tr", { hasText: "ui-a" }).getByRole("button", { name: "详情" }).click();
  await page.getByRole("button", { name: "删除客户端" }).click();
  await page.getByRole("button", { name: "删除", exact: true }).click();
  await expect(page.locator("tbody")).not.toContainText("ui-a");
});
