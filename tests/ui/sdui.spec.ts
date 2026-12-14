import { test, expect } from "@playwright/test";
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";

// 管理面 Schema 驱动界面（SDUI）冒烟：外壳由 `/api/ui/shell` 渲染、菜单来自路由表、
// 总览页四块内容都在、六个只读页是表格、写操作页（客户端 / 隧道 / 接入点 / 设置 /
// 安全策略）的表单动作真的能打通 REST。
// 与 ui.spec.ts 分开跑（那段验的是经典页），端口不同、各自一份临时库。

const PORT = Number(process.env.FRL_UI_SDUI_PORT || "18088");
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
  workDir = mkdtempSync(path.join(tmpdir(), "frl-ui-sdui-"));
  const config = path.join(workDir, "frl.toml");
  writeFileSync(
    config,
    `data_dir = "data"\n\n[admin]\nbind = "127.0.0.1:${PORT}"\npath = "/"\nui = "sdui"\n\n[log]\nlevel = "info"\n`,
  );
  execFileSync(FRL, ["--config", config, "admin", "set-password", "--password", PASSWORD], {
    cwd: workDir,
    stdio: "inherit",
  });
  server = spawn(FRL, ["--config", config, "server"], {
    cwd: workDir,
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

test("未登录跳经典界面登录，登录后回到 SDUI 总览", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  // 新外壳发现 401 会把浏览器送到 /legacy?next=1
  await expect(page).toHaveURL(/\/legacy\?next=1$/);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  // 登录成功后按 next 送回 `/`（本实例 `ui = "sdui"`，即新界面）
  await expect(page).toHaveURL(new RegExp(`^http://127\\.0\\.0\\.1:${PORT}/$`));
});

test("总览页：菜单完整 + 四块内容都由 Schema 渲染", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");

  // 路由表投影出的 9 个菜单项（菜单是唯一来源，不写第二份）
  const nav = page.locator("aside").first();
  for (const title of [
    "总览",
    "客户端",
    "隧道",
    "接入点",
    "安全策略",
    "设置",
    "配置快照",
    "连接日志",
    "审计",
  ]) {
    await expect(nav).toContainText(title);
  }

  // 指标卡（来自 /api/overview）
  await expect(page.getByText("在线客户端")).toBeVisible();
  await expect(page.getByText("运行时长")).toBeVisible();
  // 流量图（chart + echarts Pack）
  await expect(page.getByTestId("overview-traffic")).toBeVisible();
  // 接入点表（schema 里 items 绑到 overview.endpoints）
  await expect(page.getByTestId("overview-endpoints")).toContainText("default");
  // 最近操作表（独立 source：/api/audit）
  await expect(page.getByTestId("overview-audit")).toContainText("auth.login");
});

test("客户端页：筛选区真的收敛行（状态下拉 → 选「离线」→ 搜索）", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await page.waitForTimeout(800);

  // 造一台在线下的普通客户端：内置「服务端自身」的 status 是 local，正好用来区分
  await page.request.post(`http://127.0.0.1:${PORT}/api/clients`, { data: { name: "e2e-filter" } });

  await page.goto(`http://127.0.0.1:${PORT}/#/clients`);
  const table = page.getByTestId("clients-table");
  await expect(table).toContainText("服务端自身");
  await expect(table).toContainText("e2e-filter");

  // 筛选区是表单式的：选完要按「搜索」才应用
  await table.locator(".v-select .v-field").first().click();
  const overlay = page.locator(".v-overlay-container").last();
  await expect(overlay).toContainText("在线");
  await expect(overlay).toContainText("离线");
  await overlay.getByText("离线", { exact: true }).click();
  await table.getByRole("button", { name: "搜索", exact: true }).click();

  await expect(table).not.toContainText("服务端自身");
  await expect(table).toContainText("e2e-filter");

  // 关键字搜索：整行字符串包含匹配（搜 ID / 备注 / 主机都走这一条）
  await table.getByRole("button", { name: "清空", exact: true }).click();
  await expect(table).toContainText("服务端自身");
  await table.getByPlaceholder("搜索名称、ID、主机或 IP").fill("e2e-filter");
  await table.getByRole("button", { name: "搜索", exact: true }).click();
  await expect(table).not.toContainText("服务端自身");
  await expect(table).toContainText("e2e-filter");
});

test("安全策略已迁移：预设卡就位；经典页还在，两边能互相跳", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  // 菜单进安全策略：已经是 Schema 页面（三层合并的说明条 + 预设卡）
  await page.locator("aside").first().getByText("安全策略", { exact: true }).click();
  await expect(page).toHaveURL(new RegExp(`:${PORT}/#/security$`));
  await expect(page.getByTestId("security-note")).toBeVisible();
  await expect(page.getByTestId("security-preset")).toBeVisible();

  // 经典界面深链仍然有效（双轨期同一份策略两个界面都能改）
  await page.goto(`http://127.0.0.1:${PORT}/legacy#/security`);
  await expect(page.locator("#tabs")).toContainText("安全策略");

  // 经典页顶栏的「新界面」入口（回到 SDUI 的总览，再点菜单进安全策略）
  await page.click("#sdui-btn");
  await expect(page).toHaveURL(new RegExp(`:${PORT}/sdui$`));
  await page.locator("aside").first().getByText("安全策略", { exact: true }).click();
  await expect(page.getByTestId("security-note")).toBeVisible();
});

test("六个只读页：菜单切过去就是表格，控制台无报错", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  // 监听放在登录之后：未登录时外壳探测 /api/auth/me 必然 401，
  // 浏览器会把它记成一条 console error，那不是缺陷。
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(err.message));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(msg.text());
  });

  // 每页：点菜单 → 表格出现 → hash 跟着走。
  // 表格 testId 与 `pages/*.rs` 里的 test_id 对应，改页面时一起改。
  const pages: Array<[string, string, string]> = [
    ["客户端", "clients-table", "/#/clients"],
    ["隧道", "tunnels-table", "/#/tunnels"],
    ["接入点", "endpoints-table", "/#/endpoints"],
    ["配置快照", "snapshots-table", "/#/snapshots"],
    ["连接日志", "logs-table", "/#/logs"],
    ["审计", "audit-table", "/#/audit"],
  ];
  for (const [title, testId, hash] of pages) {
    await page.locator("aside").first().getByText(title, { exact: true }).click();
    await expect(page.getByTestId(testId)).toBeVisible();
    await expect(page).toHaveURL(new RegExp(`:${PORT}${hash}$`));
  }

  // 客户端页一定有内置「服务端自身」，顺带验证列渲染（名称 / 状态 / 接入方式）
  await page.locator("aside").first().getByText("客户端", { exact: true }).click();
  const clients = page.getByTestId("clients-table");
  await expect(clients).toContainText("服务端自身");
  await expect(clients).toContainText("服务端直连目标");
  await expect(clients).toContainText("内置");

  expect(errors, `控制台报错：${errors.join(" | ")}`).toEqual([]);
});

// P2 第一条写操作链路：客户端新建 → 接入码 → 停用 → 改名 → 删除。
// 全部在浏览器里完成，用来盯住「Schema 里的动作真的能打通 REST」这层——
// 只测 Schema 形状的话，`action` 写错位置、漏 refreshPage 都测不出来。
test("客户端写操作：新建 → 接入码 → 停用 → 改名 → 删除", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/clients`);
  const table = page.getByTestId("clients-table");
  await expect(table).toContainText("服务端自身");

  // 1) 新建：页头按钮 → 弹窗表单（创建成功后接入码弹窗叠在上面）
  await page.getByRole("button", { name: "新建客户端", exact: true }).click();
  await page.getByLabel("名称").fill("e2e-write");
  await page.getByRole("button", { name: "创建并生成接入码", exact: true }).click();

  // 2) 接入码弹窗：只在本次显示、可复制
  const invite = page.getByRole("dialog").last();
  await expect(invite).toContainText("接入码只在本次显示");
  await expect(invite).toContainText("frl1://");
  // 图层页脚不在 role=dialog 子树里（渲染成 contentinfo），按页面级定位
  await expect(page.getByRole("button", { name: "复制接入码" })).toBeVisible();
  await page.getByRole("button", { name: "完成", exact: true }).click();
  // 完成要一次关掉两层（新建弹窗 + 接入码弹窗）：双层关闭是这轮新交互的关键点
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(table).toContainText("e2e-write");

  // 2.5) 重新签发必须先确认（接入码取码即轮换，直接点就换码曾是线上事故）：
  //      行内只有「隧道 / 管理」两个按钮，动作在「管理」抽屉里
  //      确认框出现 → 取消 → 不发任何 /enroll 请求
  const row = () => table.locator("tbody tr", { hasText: "e2e-write" });
  const manage = async () => {
    await row().getByRole("button", { name: "管理", exact: true }).click();
    const drawer = page.getByRole("dialog").last();
    await expect(drawer).toContainText("管理客户端");
    return drawer;
  };
  const enrolls: string[] = [];
  page.on("request", (r) => {
    if (r.url().includes("/enroll")) enrolls.push(r.url());
  });
  let drawer = await manage();
  await drawer.getByRole("button", { name: "重新签发", exact: true }).click();
  const reissue = page.getByRole("alertdialog");
  await expect(reissue).toContainText("无法回看");
  await reissue.getByRole("button", { name: "取消", exact: true }).click();
  await expect(page.getByRole("alertdialog")).toHaveCount(0);
  expect(enrolls).toEqual([]);
  // 取消确认框后回到「管理」抽屉；按 Esc 关掉它
  await expect(page.getByRole("dialog").last()).toContainText("管理客户端");
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 3) 停用：确认框 → PATCH → 关「管理」抽屉并整页刷新（状态变「已停用」）
  drawer = await manage();
  await drawer.getByRole("button", { name: "停用", exact: true }).click();
  const confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("停用这台客户端？");
  await confirm.getByRole("button", { name: "停用", exact: true }).click();
  await expect(row()).toContainText("已停用");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 4) 改名：编辑抽屉叠在「管理」抽屉上面，带出原值，保存后两层一起关、列表跟着变
  drawer = await manage();
  await drawer.getByRole("button", { name: "编辑", exact: true }).click();
  const edit = page.getByRole("dialog").last();
  await expect(edit.getByLabel("名称")).toHaveValue("e2e-write");
  await edit.getByLabel("名称").fill("e2e-write-2");
  await edit.getByRole("button", { name: "保存", exact: true }).click();
  await expect(table).toContainText("e2e-write-2");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 5) 删除：确认后行消失（隧道随外键级联，提示里写清楚了）
  const renamed = () => table.locator("tbody tr", { hasText: "e2e-write-2" });
  drawer = await manage();
  await drawer.getByRole("button", { name: "删除", exact: true }).click();
  const drop = page.getByRole("alertdialog");
  await expect(drop).toContainText("删除这台客户端？");
  await drop.getByRole("button", { name: "删除", exact: true }).click();
  await expect(table).not.toContainText("e2e-write-2");
  await expect(table).toContainText("服务端自身");
  await expect(page.getByRole("dialog")).toHaveCount(0);
});

// P2 第二刀：隧道页的写操作（新建 → 编辑 → 停用 → 删除）。
// 顺带盯住「客户端下拉走 /api/clients 远程选项」这条——选不出来的话创建必失败。
test("隧道写操作：新建 → 编辑 → 停用 → 删除", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/tunnels`);
  const table = page.getByTestId("tunnels-table");
  await expect(table).toContainText("还没有隧道");

  // 1) 新建：页头按钮 → 弹窗 → 客户端下拉（远程选项）→ 填目标 → 创建
  //    页面筛选区也有 .v-select，必须把定位限定在弹窗里
  await page.getByRole("button", { name: "新建隧道", exact: true }).click();
  const create = page.getByRole("dialog").last();
  await create.locator(".v-select .v-field").first().click();
  await expect(page.locator(".v-overlay-container .v-list-item").first()).toBeVisible();
  await page.locator(".v-overlay-container .v-list-item").first().click();
  await page.getByLabel("隧道名称").fill("e2e-ssh");
  await page.getByLabel("内网地址").fill("127.0.0.1");
  await page.getByLabel("内网端口").fill("22");
  await page.getByRole("button", { name: "创建", exact: true }).click();

  const row = () => table.locator("tbody tr", { hasText: "e2e-ssh" });
  await expect(row()).toContainText("127.0.0.1:22");
  await expect(row()).toContainText("运行中");

  // 行内只有「连接 / 管理」两个按钮，动作在「管理」抽屉里
  const manage = async () => {
    await row().getByRole("button", { name: "管理", exact: true }).click();
    const drawer = page.getByRole("dialog").last();
    await expect(drawer).toContainText("管理隧道");
    return drawer;
  };

  // 2) 编辑：抽屉叠在「管理」抽屉上面，带出原值；只改名称，保存后两层一起关、列表刷新
  let drawer = await manage();
  await drawer.getByRole("button", { name: "编辑", exact: true }).click();
  const edit = page.getByRole("dialog").last();
  await expect(edit.getByLabel("名称")).toHaveValue("e2e-ssh");
  // 协议是创建时定死的：编辑表单里没有「协议」字段
  await expect(edit.getByText("协议", { exact: true })).toHaveCount(0);
  await edit.getByLabel("名称").fill("e2e-ssh-2");
  await edit.getByRole("button", { name: "保存", exact: true }).click();
  await expect(table).toContainText("e2e-ssh-2");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 3) 停用：确认框 → 状态变「已停止 / 已禁用」，「管理」抽屉里按钮变「启用」
  const renamed = () => table.locator("tbody tr", { hasText: "e2e-ssh-2" });
  drawer = await manage();
  await drawer.getByRole("button", { name: "停用", exact: true }).click();
  const confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("停用这条隧道？");
  await confirm.getByRole("button", { name: "停用", exact: true }).click();
  await expect(renamed()).toContainText("已停止");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 4) 删除：确认后行消失
  drawer = await manage();
  await drawer.getByRole("button", { name: "删除", exact: true }).click();
  const drop = page.getByRole("alertdialog");
  await expect(drop).toContainText("删除这条隧道？");
  await drop.getByRole("button", { name: "删除", exact: true }).click();
  await expect(table).toContainText("还没有隧道");
  await expect(page.getByRole("dialog")).toHaveCount(0);
});

// P2 第三刀：接入点的增删改与手动重载。
// 接入点写接口返回的是「重载报告」，是否真的在听以状态列（running / stopped）为准——
// 所以这里每一步都核对表格里的状态，而不是只看「保存成功」的提示。
test("接入点写操作：新建 → 编辑 → 停用/启用 → 删除 → 重载监听", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/endpoints`);
  const table = page.getByTestId("endpoints-table");
  await expect(table).toContainText("default");

  // 1) 新建：页头按钮 → 弹窗；名称 + 监听地址，方式留空 → 服务端给安全默认（全是加密方式）
  await page.getByRole("button", { name: "新增接入点", exact: true }).click();
  await page.getByLabel("名称").fill("e2e-port");
  await page.getByLabel("监听地址").fill("127.0.0.1:18443");
  await page.getByRole("button", { name: "添加并监听", exact: true }).click();

  const row = () => table.locator("tbody tr", { hasText: "e2e-port" });
  await expect(row()).toContainText("127.0.0.1:18443");
  await expect(row()).toContainText("生效中");
  // 安全默认：不会自动带上明文方式
  await expect(row()).not.toContainText("明文");

  // 2) 编辑：改监听地址，保存后列表跟着变
  await row().getByRole("button", { name: "编辑", exact: true }).click();
  const drawer = page.getByRole("dialog").last();
  await expect(drawer.getByLabel("监听地址")).toHaveValue("127.0.0.1:18443");
  await drawer.getByLabel("监听地址").fill("127.0.0.1:18444");
  await drawer.getByRole("button", { name: "保存", exact: true }).click();
  await expect(row()).toContainText("127.0.0.1:18444");
  await expect(row()).toContainText("生效中");

  // 3) 停用：确认后状态变「已停用」；再启用回到「生效中」
  await row().getByRole("button", { name: "停用", exact: true }).click();
  const confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("停用这个接入点？");
  await confirm.getByRole("button", { name: "停用", exact: true }).click();
  await expect(row()).toContainText("已停用");
  await row().getByRole("button", { name: "启用", exact: true }).click();
  await expect(row()).toContainText("生效中");

  // 4) 删除：确认后行消失
  await row().getByRole("button", { name: "删除", exact: true }).click();
  const drop = page.getByRole("alertdialog");
  await expect(drop).toContainText("删除这个接入点？");
  await drop.getByRole("button", { name: "删除", exact: true }).click();
  await expect(table).not.toContainText("e2e-port");
  await expect(table).toContainText("default");

  // 5) 重载监听：不确认直接请求，成功提示说明失败项看状态列
  //    （页头动作挂在 page 上，不在表格的 testId 子树里）
  await page.getByRole("button", { name: "重载监听" }).click();
  await expect(page.getByText("已按当前配置重建监听")).toBeVisible();
});

// 设置页：每张卡一张表单、PATCH 只送该卡字段；口令一致性的本地校验不发请求。
// 之前在调试脚本里验过，正式化时同时盯住「数值以字符串进出」这条——
// number 组件会把空初值变成 0，这里必须还是 input-text。
test("设置页写操作：改日志保留生效；口令两次不一致被本地拦住", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/settings`);
  const logs = page.getByTestId("settings-logs");
  await expect(logs).toBeVisible();

  // 1) 改一项：保存 → 接口里能读回新值（字符串进出，服务端是唯一裁决者）
  await logs.getByLabel("连接日志保留（天）").fill("5");
  await logs.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByText("设置已保存").first()).toBeVisible();
  const settings = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/settings`)
  ).json();
  expect(settings.items.log_retention_days).toBe("5");

  // 2) 口令卡：两次输入不一致 → 字段规则在浏览器里拦住，不产生任何请求
  const posts: string[] = [];
  page.on("request", (r) => {
    if (r.method() === "POST") posts.push(r.url());
  });
  const pw = page.getByTestId("settings-password");
  await pw.getByLabel("当前口令").fill(PASSWORD);
  await pw.getByLabel("新口令", { exact: true }).fill("new-Passw0rd");
  await pw.getByLabel("确认新口令").fill("mismatch");
  await pw.getByRole("button", { name: "修改口令" }).click();
  await expect(pw.getByText("两次输入的新口令不一致")).toBeVisible();
  expect(posts.filter((u) => u.includes("/api/auth/password"))).toEqual([]);
});

// 安全策略页：继承语义由服务端归一化承担（等于基线的值自动并入 reset 回到继承），
// 所以这条链在浏览器里只做「改 → 存 → 读回」，再用 strict 的 422 验一次错误提示。
test("安全策略写操作：覆盖 → 改回基线即继承 → 清除全部覆盖 → 切预设 → strict 拒绝放宽", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/security`);
  const presetCard = page.getByTestId("security-preset");
  const capacity = page.getByTestId("security-capacity");
  await expect(capacity).toBeVisible();

  const readSecurity = async () =>
    (await page.request.get(`http://127.0.0.1:${PORT}/api/security`)).json();

  // 1) 改一项（balanced 基线 500）→ 显式覆盖进 overrides，清覆盖按钮出现
  await capacity.getByLabel("客户端总数").fill("600");
  await capacity.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByText("策略已保存").first()).toBeVisible();
  let security = await readSecurity();
  expect(security.effective.max_clients).toBe(600);
  expect(security.overrides.max_clients).toBe(600);
  expect(security.override_keys).toContain("max_clients");
  await expect(presetCard.getByTestId("security-clear-overrides")).toBeVisible();

  // 2) 改回基线值 → 服务端归一化把它并进 reset，覆盖消失（继承语义在浏览器里只表现为「填回基线」）
  await capacity.getByLabel("客户端总数").fill("500");
  await capacity.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByText("策略已保存").first()).toBeVisible();
  security = await readSecurity();
  expect(security.effective.max_clients).toBe(500);
  expect(security.overrides.max_clients).toBeUndefined();
  expect(security.override_keys).not.toContain("max_clients");

  // 3) 再造一个覆盖 → 「清除全部覆盖」确认后回到基线，按钮随 override_keys 消失
  await capacity.getByLabel("客户端总数").fill("600");
  await capacity.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByText("策略已保存").first()).toBeVisible();
  await presetCard.getByTestId("security-clear-overrides").click();
  const confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("清除全部覆盖？");
  await confirm.getByRole("button", { name: "清除覆盖", exact: true }).click();
  await expect(page.getByText("已回到预设基线").first()).toBeVisible();
  security = await readSecurity();
  expect(security.effective.max_clients).toBe(500);
  expect(security.override_keys).toEqual([]);

  // 4) 切预设：先造一个覆盖 → 选 strict → 勾「同时清除全部覆盖」
  //    → 提交后 preset 变了、覆盖也归零（clear_overrides 由服务端展开成 reset）
  await capacity.getByLabel("客户端总数").fill("600");
  await capacity.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByText("策略已保存").first()).toBeVisible();
  const switchBtn = presetCard.getByRole("button", { name: "切换预设", exact: true });
  await presetCard.getByText("strict — 只放行加密接入，白名单强制").click();
  // checkbox 点容器中心不切换（中心落在空白处），要点 label 文本
  await presetCard.getByTestId("security-clear-on-switch").getByText("同时清除全部覆盖", { exact: true }).click();
  await switchBtn.click();
  await expect(page.getByText("预设已切换").first()).toBeVisible();
  security = await readSecurity();
  expect(security.preset).toBe("strict");
  expect(security.effective.max_clients).toBe(500);
  expect(security.override_keys).toEqual([]);

  // 5) strict 下放宽（基线并发流 1024 → 99999）→ 422，内核读不到响应体，
  //    提示是静态文案；「保存失败」出现在 snackbar 里
  await capacity.getByLabel("单客户端并发流").fill("99999");
  await capacity.getByRole("button", { name: "保存", exact: true }).click();
  await expect(
    page.getByText(/保存失败：取值越界，或 strict 预设下只能收紧/).first(),
  ).toBeVisible();
});

// 配置快照：差异预览（服务端算好给行）+ 回滚（确认后精确恢复）。
// 放在最后一条：回滚会改配置，前面的用例不受影响。
test("配置快照：差异预览与回滚", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.fill("#login-user", "admin");
  await page.fill("#login-pass", PASSWORD);
  await page.click("#login-btn");
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  // 不依赖前面的用例留下多少快照：自己造两次设置变更（每次变更留一份快照）
  for (const days of ["7", "9"]) {
    await page.request.patch(`http://127.0.0.1:${PORT}/api/settings`, {
      data: { log_retention_days: days },
    });
  }
  await page.goto(`http://127.0.0.1:${PORT}/#/snapshots`);
  const table = page.getByTestId("snapshots-table");
  const rows = table.locator("tbody tr");
  await expect(rows.first()).toContainText("查看差异");

  // 当前版本没有回滚按钮（回滚到自己等于没回滚）
  await expect(rows.first()).toContainText("当前");
  await expect(rows.first().getByRole("button", { name: "回滚", exact: true })).toHaveCount(0);

  // 差异预览：抽屉里的表来自 /api/config/snapshots/{rev}/diff
  await rows.first().getByRole("button", { name: "查看差异", exact: true }).click();
  const drawer = page.getByRole("dialog").last();
  await expect(drawer).toContainText("回滚到 #");
  await expect(drawer.getByTestId("snapshot-diff-table")).toBeVisible();
  const currentRevision = (
    await (await page.request.get(`http://127.0.0.1:${PORT}/api/config/snapshots?limit=1`)).json()
  ).items[0].revision;
  const diff = await (
    await page.request.get(
      `http://127.0.0.1:${PORT}/api/config/snapshots/${currentRevision}/diff`,
    )
  ).json();
  expect(Array.isArray(diff.items)).toBe(true);
  expect(diff.revision).toBe(currentRevision);
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 回滚到最早的一版：确认 → POST → 提示 + 新快照（回滚本身也留一份快照）
  const latestRevision = async () =>
    (await (await page.request.get(`http://127.0.0.1:${PORT}/api/config/snapshots?limit=1`)).json())
      .items[0].revision;
  const before = await latestRevision();
  // 回滚按钮在「非当前版本」的行上；行数多于一条时才回滚
  expect(await rows.count(), "快照列表至少两条").toBeGreaterThan(1);
  await rows.last().getByRole("button", { name: "回滚", exact: true }).click();
  const confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("回滚到这一版？");
  await confirm.getByRole("button", { name: "回滚", exact: true }).click();
  await expect(page.getByText(/已回滚到 #/).first()).toBeVisible();
  const after = await latestRevision();
  expect(after).toBeGreaterThan(before);
});