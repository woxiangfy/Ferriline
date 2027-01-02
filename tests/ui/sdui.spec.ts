import { test, expect } from "@playwright/test";
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import * as net from "node:net";
import { tmpdir } from "node:os";
import * as path from "node:path";

// 管理面 Schema 驱动界面（SDUI）冒烟：外壳由 `/api/ui/shell` 渲染、菜单来自路由表、
// 总览页四块内容都在、七个只读页是表格、写操作页（客户端 / 隧道 / 接入点 / 设置 /
// 安全策略 / API 令牌）的表单动作真的能打通 REST；未登录时在同一个外壳里渲染 `/api/ui/login`。
// 对外探针 `/v1/*` 只认 Bearer 令牌（与 Web Cookie 会话独立），这里只等 Web 外壳 200 即可。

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
      // 等 Web 外壳可访问（旧免鉴权 /healthz 已移除，/v1/healthz 要 Bearer 令牌）
      const res = await fetch(`http://127.0.0.1:${PORT}/`);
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
    `data_dir = "data"\n\n[admin]\nbind = "127.0.0.1:${PORT}"\npath = "/"\n\n[log]\nlevel = "info"\n`,
  );
  // 国家名单的写入要求 GeoIP 库可用：给一份最小库，安全策略页才能回显已保存的名单
  mkdirSync(path.join(workDir, "data", "geoip"), { recursive: true });
  writeFileSync(
    path.join(workDir, "data", "geoip", "country-v4.csv"),
    "1.0.0.0,1.0.0.255,US\n2.0.0.0,2.0.0.255,JP\n",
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

async function login(page: import("@playwright/test").Page): Promise<void> {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  // 输入框按 label 定位：Budding 的 testId 落在 VTextField 根包装上，不是 <input> 本身
  await page.getByLabel("用户名", { exact: true }).fill("admin");
  await page.getByLabel("口令", { exact: true }).fill(PASSWORD);
  await page.getByTestId("login-btn").click();
  await expect(page.getByText("近 24 小时流量")).toBeVisible();
}

test("未登录显示登录页，登录后进入 SDUI 总览", async ({ page }) => {
  await page.goto(`http://127.0.0.1:${PORT}/`);
  // 外壳发现 401 后在原地渲染 `/api/ui/login` 下发的登录表单（不再跳转旧页）
  await expect(page.getByTestId("login-card")).toBeVisible();
  await expect(page).toHaveURL(new RegExp(`^http://127\\.0\\.0\\.1:${PORT}/$`));
  await page.getByLabel("用户名", { exact: true }).fill("admin");
  await page.getByLabel("口令", { exact: true }).fill(PASSWORD);
  await page.getByTestId("login-btn").click();
  await expect(page.getByText("近 24 小时流量")).toBeVisible();
  await expect(page).toHaveURL(new RegExp(`^http://127\\.0\\.0\\.1:${PORT}/$`));
});

test("总览页：菜单完整 + 四块内容都由 Schema 渲染", async ({ page }) => {
  await login(page);

  // 路由表投影出的 11 个菜单项（菜单是唯一来源，不写第二份）
  const nav = page.locator("aside").first();
  for (const title of [
    "总览",
    "流量",
    "客户端",
    "隧道",
    "接入点",
    "安全策略",
    "API 令牌",
    "连接日志",
    "审计",
    "配置快照",
    "设置",
  ]) {
    await expect(nav).toContainText(title);
  }
  // 菜单顺序以路由表为准：监控 → 接入与转发资源 → 安全凭据 → 记录类 → 设置收尾
  const routes = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/ui/routes`)
  ).json();
  expect(routes.map((route: { name: string }) => route.name)).toEqual([
    "overview",
    "traffic",
    "clients",
    "tunnels",
    "endpoints",
    "security",
    "api_tokens",
    "logs",
    "audit",
    "snapshots",
    "settings",
  ]);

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

test("流量页：独立图表、范围切换与隧道筛选由 Schema 渲染", async ({ page }) => {
  await login(page);
  await page.locator("aside").first().getByText("流量", { exact: true }).click();
  await expect(page).toHaveURL(new RegExp(`:${PORT}/#/traffic$`));
  await expect(page.getByTestId("traffic-chart")).toBeVisible();
  await expect(page.getByTestId("traffic-range")).toContainText("24 小时");
  await expect(page.getByTestId("traffic-tunnel")).toBeVisible();
  // 独立页的数据源仍走 /api/stats/traffic，且页面不自动刷新
  const req = await page.request.get(`http://127.0.0.1:${PORT}/api/ui/pages/traffic`);
  expect(req.ok()).toBeTruthy();
  const schema = await req.json();
  expect(schema.source.reloadOn).toEqual(["range", "tunnelId"]);
  expect(schema.source.url).toContain("/api/stats/traffic?from=");
});

test("客户端页：筛选区真的收敛行（状态下拉 → 选「离线」→ 搜索）", async ({ page }) => {
  await login(page);
  await page.waitForTimeout(800);

  // 造一台在线下的普通客户端：内置「服务端自身」的 status 是 local，正好用来区分
  await page.request.post(`http://127.0.0.1:${PORT}/api/clients`, { data: { name: "e2e-filter" } });

  await page.goto(`http://127.0.0.1:${PORT}/#/clients`);
  const table = page.getByTestId("clients-table");
  await expect(table).toContainText("服务端自身");
  await expect(table).toContainText("e2e-filter");

  await expect(table).toContainText("版本");
  await expect(table).not.toContainText("主机 / 版本");
  await expect(table).not.toContainText("凭据到期");

  // 筛选全在表头弹窗里：状态列漏斗 → 选「离线」→ 搜索；不再有表格上方的筛选条
  await expect(table.locator(".bud-query-table-filter")).toHaveCount(0);
  await table.locator("th", { hasText: "状态" }).locator(".bud-table-filter-trigger").click();
  const overlay = page.locator(".bud-table-filter-popover").last();
  await expect(overlay).toContainText("在线");
  await expect(overlay).toContainText("离线");
  await overlay.getByText("离线", { exact: true }).click();
  await overlay.getByRole("button", { name: "搜索", exact: true }).click();

  await expect(table).not.toContainText("服务端自身");
  await expect(table).toContainText("e2e-filter");

  // 关键字搜索在名称列的表头弹窗里：按行字段（名称 / 备注）做包含匹配
  await table.locator("th", { hasText: "名称" }).locator(".bud-table-filter-trigger").click();
  const searchPopover = page.locator(".bud-table-filter-popover").last();
  await searchPopover
    .getByRole("textbox", { name: "名称包含" })
    .fill("e2e-filter");
  await searchPopover.getByRole("button", { name: "搜索", exact: true }).click();
  await expect(table).not.toContainText("服务端自身");
  await expect(table).toContainText("e2e-filter");
});

test("安全策略页：竖向标签页就位", async ({ page }) => {
  await login(page);
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  // 菜单进安全策略：标题与副标题由顶栏承担，页头不再有整段说明；正文直接是五个控制段的竖向标签页
  await page.locator("aside").first().getByText("安全策略", { exact: true }).click();
  await expect(page).toHaveURL(new RegExp(`:${PORT}/#/security$`));
  await expect(page.getByTestId("security-note")).toHaveCount(0);
  const tabs = page.getByTestId("security-tabs");
  await expect(tabs).toBeVisible();
  for (const label of ["访问控制", "容量上限", "限流与封禁", "凭据与接入", "来源与国家"]) {
    await expect(tabs).toContainText(label);
  }
  // 国家三态表单在最后一个竖向标签里，切过去要能渲染（单个自动补全输入，不是两个输入）
  await tabs.getByRole("tab", { name: "来源与国家", exact: true }).click();
  const geo = page.getByTestId("security-geo");
  await expect(geo).toBeVisible();
  await expect(geo).toContainText("国家 / 地区限制");
  await expect(geo).toContainText("不启用");
  await expect(geo).toContainText("黑名单");
  await expect(geo).toContainText("白名单");
  // 选「白名单」后才出现唯一一个国家输入框（多选自动补全）
  await geo.getByRole("radio", { name: "白名单", exact: true }).check();
  await expect(geo.getByRole("combobox", { name: "允许国家 / 地区" })).toBeVisible();
  // 「黑名单」只是换标签，输入框仍然只有一个
  await geo.getByRole("radio", { name: "黑名单", exact: true }).check();
  await expect(geo.getByRole("combobox", { name: "拒绝国家 / 地区" })).toBeVisible();
  await expect(geo.getByRole("combobox", { name: "允许国家 / 地区" })).toHaveCount(0);

  // 回归（用户截图报过）：已保存的全局白名单必须回显成「白名单 + 国家 chip」，
  // 且「只点保存」不能把两条名单一起清空（事件模式的 values 只有动过的字段）。
  await page.request.patch(`http://127.0.0.1:${PORT}/api/security`, {
    data: { allow_countries: "US,JP", deny_countries: "" },
  });
  // 同 URL 的 goto 不会重新加载文档（只有 hash 变化），必须整页刷新拿新 source
  await page.reload();
  await page.getByRole("tab", { name: "来源与国家", exact: true }).click();
  await expect(geo.getByRole("radio", { name: "白名单", exact: true })).toBeChecked();
  await expect(geo.locator(".v-chip")).toHaveText(["US", "JP"]);
  await geo.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByText("策略已保存（已清空 fail2ban 状态）")).toBeVisible();
  const saved = (await (await page.request.get(`http://127.0.0.1:${PORT}/api/security`)).json()) as {
    effective: { allow_countries: string; deny_countries: string };
  };
  expect(saved.effective.allow_countries).toBe("US,JP");
  expect(saved.effective.deny_countries).toBe("");
  // 收尾恢复基线（等于基线的值会被归一化回「继承」），后面的写操作用例从零覆盖开始
  await page.request.patch(`http://127.0.0.1:${PORT}/api/security`, {
    data: { allow_countries: "", deny_countries: "" },
  });

});

test("七个只读页：菜单切过去就是表格，控制台无报错", async ({ page }) => {
  await login(page);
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
    ["API 令牌", "api-tokens-table", "/#/api_tokens"],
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

test("连接日志与审计：筛选和搜索都在表头弹窗里", async ({ page }) => {
  await login(page);
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  // 连接日志：结果列表头漏斗 → 三档选项；不再有表格上方的筛选条
  await page.goto(`http://127.0.0.1:${PORT}/#/logs`);
  const logs = page.getByTestId("logs-table");
  await expect(logs).toBeVisible();
  await expect(logs.locator(".bud-table-filter-trigger").first()).toBeVisible();
  await logs.locator("th", { hasText: "结果" }).locator(".bud-table-filter-trigger").click();
  const resultPopover = page.locator(".bud-table-filter-popover").last();
  for (const label of ["正常", "失败", "拒绝"]) {
    await expect(resultPopover).toContainText(label);
  }

  // 审计：详情列的表头是搜索框（magnify），弹窗里能输入
  await page.goto(`http://127.0.0.1:${PORT}/#/audit`);
  const audit = page.getByTestId("audit-table");
  await expect(audit).toBeVisible();
  await audit.locator("th", { hasText: "详情" }).locator(".bud-table-filter-trigger").click();
  const searchPopover = page.locator(".bud-table-filter-popover").last();
  await expect(searchPopover.locator("input")).toBeVisible();
});

test("被拒绝的访问能在连接日志里看到（结果=拒绝，带原因）", async ({ page }) => {
  await login(page);
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  // 造一条本机归属隧道：拒绝 127.0.0.1，并强制把拒绝记进连接日志（tunnel 级三态 = 1）
  const created = await page.request.post(`http://127.0.0.1:${PORT}/api/tunnels`, {
    data: {
      client_name: "server-self",
      name: "e2e-denied",
      kind: "tcp",
      target_host: "127.0.0.1",
      target_port: 9,
      deny_cidrs: "127.0.0.1/32",
      log_denied: 1,
    },
  });
  expect(created.ok()).toBeTruthy();
  const tunnel = await created.json();
  const tunnelId: number = tunnel.id;
  const publicPort: number = tunnel.public_port;

  try {
    // 等目标端口起监听（本机隧道的公网端口由服务端自己 bind）
    await expect
      .poll(
        async () => {
          const list = await (
            await page.request.get(`http://127.0.0.1:${PORT}/api/tunnels`)
          ).json();
          return list.items.find((item: { id: number }) => item.id === tunnelId)?.state;
        },
        { timeout: 10_000 },
      )
      .toBe("running");

    // 从 127.0.0.1 连一下公网端口：来源命中拒绝名单，连接会被闸门拒掉
    await new Promise<void>((resolve) => {
      const socket = net.connect({ host: "127.0.0.1", port: publicPort }, () => {
        socket.destroy();
        resolve();
      });
      socket.on("error", () => resolve());
      socket.setTimeout(1500, () => {
        socket.destroy();
        resolve();
      });
    });

    // API 侧先确认拒绝记录已落库（stage=denied 与 result=denied 同时成立）
    let row:
      | { stage: string; result: string; error: string | null }
      | undefined;
    await expect
      .poll(
        async () => {
          const res = await (
            await page.request.get(
              `http://127.0.0.1:${PORT}/api/logs/connections?limit=50&tunnel_id=${tunnelId}`,
            )
          ).json();
          row = res.items.find((item: { stage: string }) => item.stage === "denied");
          return row?.result;
        },
        { timeout: 10_000 },
      )
      .toBe("denied");
    expect(row?.error).toContain("拒绝");

    // UI：日志页能看到「拒绝」；隧道 / 客户端列显示「名字 (#id)」而不是裸 id
    await page.goto(`http://127.0.0.1:${PORT}/#/logs`);
    const table = page.getByTestId("logs-table");
    await expect(table).toContainText("拒绝");
    await expect(table).toContainText(`e2e-denied (#${tunnelId})`);
    await expect(table).toContainText("服务端自身 (#");
    await table.locator("th", { hasText: "结果" }).locator(".bud-table-filter-trigger").click();
    const popover = page.locator(".bud-table-filter-popover").last();
    await popover.getByText("拒绝", { exact: true }).click();
    await popover.getByRole("button", { name: "搜索", exact: true }).click();
    await expect(table).toContainText("拒绝");
  } finally {
    await page.request.delete(`http://127.0.0.1:${PORT}/api/tunnels/${tunnelId}`);
  }
});

// P2 第一条写操作链路：客户端新建 → 接入码 → 停用 → 改名 → 删除。
// 全部在浏览器里完成，用来盯住「Schema 里的动作真的能打通 REST」这层——
// 只测 Schema 形状的话，`action` 写错位置、漏 refreshPage 都测不出来。
test("客户端写操作：新建 → 接入码 → 停用 → 改名 → 删除", async ({ page }) => {
  await login(page);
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
  //      行内只剩「管理」一个按钮，其余动作在「管理」抽屉里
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

  // 4) 改名：名称即编辑入口——点名称弹窗（带出原值，单层收尾、列表跟着变）
  await row().getByTestId("clients-name-edit").click();
  const edit = page.getByRole("dialog").last();
  await expect(edit).toContainText("编辑客户端");
  await expect(edit.getByLabel("名称")).toHaveValue("e2e-write");
  await edit.getByLabel("名称").fill("e2e-write-2");
  await edit.getByRole("button", { name: "保存", exact: true }).click();
  await expect(table).toContainText("e2e-write-2");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 4.2) 「隧道」列数量即入口：点击弹出该客户端名下的隧道（预填客户端筛选）
  await row().getByTestId("clients-tunnels").click();
  const tunnelsDrawer = page.getByRole("dialog").last();
  await expect(tunnelsDrawer).toContainText("还没有任何隧道");
  // Esc 关抽屉偶发落在开层动画期间被吞（内核 overlay 注册 keydown 前），重试按键
  for (let i = 0; i < 3; i++) {
    if ((await page.getByRole("dialog").count()) === 0) break;
    await page.keyboard.press("Escape");
    await page.waitForTimeout(400);
  }
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 4.5) 策略抽屉回显：`/api/clients` 随行下发 policy；只点保存不能把名单清空
  //      （PUT 是整体替换语义，事件模式的 values 只含动过的字段——曾因此清空过）
  const clientsList = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/clients`)
  ).json();
  const clientId = clientsList.items.find((c: { name: string }) => c.name === "e2e-write-2").id;
  await page.request.put(`http://127.0.0.1:${PORT}/api/clients/${clientId}/policy`, {
    data: {
      allowed_carriers: ["wss"],
      allowed_kinds: ["tcp"],
      ip_allowlist: ["10.0.0.0/8"],
      target_allowlist: ["nas.local:22"],
      max_streams: 64,
      commands_disabled: true,
    },
  });
  await page.reload();
  drawer = await manage();
  await drawer.getByRole("button", { name: "策略", exact: true }).click();
  const policyDrawer = page.getByRole("dialog").last();
  await expect(policyDrawer.locator(".v-chip")).toHaveText(["WSS", "TCP"]);
  await expect(policyDrawer.getByLabel("IP 白名单")).toHaveValue("10.0.0.0/8");
  await expect(policyDrawer.getByLabel("目标白名单")).toHaveValue("nas.local:22");
  await expect(policyDrawer.getByLabel("并发流上限")).toHaveValue("64");
  await expect(policyDrawer.getByLabel("禁止命令下发")).toBeChecked();
  await policyDrawer.getByRole("button", { name: "保存策略", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  const keptPolicy = (
    await (
      await page.request.get(`http://127.0.0.1:${PORT}/api/clients/${clientId}/policy`)
    ).json()
  ).policy;
  expect(keptPolicy).toMatchObject({
    allowed_carriers: ["wss"],
    allowed_kinds: ["tcp"],
    ip_allowlist: ["10.0.0.0/8"],
    target_allowlist: ["nas.local:22"],
    max_streams: 64,
    commands_disabled: true,
  });

  // 4.8) 命令入口：离线客户端按 command_ready 显示置灰态（悬停说明由 tooltip 承担）
  const renamed = () => table.locator("tbody tr", { hasText: "e2e-write-2" });
  await expect(renamed().getByTestId("clients-command-blocked")).toBeVisible();
  await expect(renamed().getByTestId("clients-command-blocked")).toBeDisabled();
  await expect(renamed().getByTestId("clients-command")).toBeHidden();

  // 5) 删除：确认后行消失（隧道随外键级联，提示里写清楚了）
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
  await login(page);
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/tunnels`);
  const table = page.getByTestId("tunnels-table");
  await expect(table).toContainText("还没有隧道");

  // 1) 新建：页头按钮 → 弹窗 → 客户端下拉（远程选项）→ 填目标 → 创建
  //    页面筛选区也有 .v-select，必须把定位限定在弹窗里
  await page.getByRole("button", { name: "新建隧道", exact: true }).click();
  const create = page.getByRole("dialog").last();

  // 0) 回归：类型切到「域名（HTTP / HTTPS）」后必须出现「域名」与「协议」字段。
  //    `sni_host` 的 visibleOn 曾误写成 `values.kind`，切了也不显示，等于 UI 建不出域名隧道。
  //    弹窗里的 v-select 依次是：客户端(0) / 类型(1) / 协议(2) / PROXY(3)（协议仅在域名下出现）。
  const kindSelect = create.locator(".v-select").nth(1);
  await kindSelect.locator(".v-field").click();
  await page.locator(".v-overlay-container .v-list-item", { hasText: "域名（HTTP / HTTPS）" }).first().click();
  await expect(create.getByLabel("域名", { exact: true })).toBeVisible();
  await expect(create.locator(".v-select")).toHaveCount(4);
  // 切回 TCP，后面的用例继续建普通隧道
  await kindSelect.locator(".v-field").click();
  await page.locator(".v-overlay-container .v-list-item", { hasText: "TCP" }).first().click();
  await expect(create.getByLabel("域名", { exact: true })).toHaveCount(0);
  await expect(create.locator(".v-select")).toHaveCount(3);

  await create.locator(".v-select .v-field").first().click();
  await expect(page.locator(".v-overlay-container .v-list-item").first()).toBeVisible();
  await page.locator(".v-overlay-container .v-list-item").first().click();
  await page.getByLabel("隧道名称").fill("e2e-ssh");
  await page.getByLabel("内网地址").fill("127.0.0.1");
  await page.getByLabel("内网端口").fill("22");
  await page.getByRole("button", { name: "创建", exact: true }).click();

  const row = () => table.locator("tbody tr", { hasText: "e2e-ssh" });
  await expect(row()).toContainText("127.0.0.1:22");
  // 监听器由 supervisor 异步绑定：新建响应里的 state 仍可能是 stopped，
  // 且列表不自动轮询。先等后端状态变成 running，再点工具栏「刷新」。
  await expect
    .poll(async () => {
      const list = (await (
        await page.request.get(`http://127.0.0.1:${PORT}/api/tunnels`)
      ).json()) as { items: { name: string; state: string }[] };
      return list.items.find((item) => item.name === "e2e-ssh")?.state;
    })
    .toBe("running");
  // 页头与表格工具栏各有一个「刷新」：点表格工具栏里那个
  await table.getByRole("button", { name: "刷新", exact: true }).click();
  await expect(row()).toContainText("运行中");

  // 「定时」列的修改按钮 → 80vw 宽抽屉（宽度断言用视口占比）；新增规则是表格工具栏按钮 → 弹窗
  await row().getByTestId("tunnels-schedule-edit").click();
  const scheduleDrawer = page.getByRole("dialog").last();
  await expect(scheduleDrawer).toContainText("定时规则");
  const box = await scheduleDrawer.boundingBox();
  const viewport = page.viewportSize()!;
  expect(box!.width).toBeGreaterThan(viewport.width * 0.7);
  await scheduleDrawer.getByRole("button", { name: "新增规则", exact: true }).click();
  const addRule = page.getByRole("dialog").last();
  await expect(addRule).toContainText("新增定时规则");
  await addRule.getByRole("button", { name: "取消", exact: true }).click();
  // 先等「新增规则」弹窗退场只剩下面的抽屉：退场动画还没结束就按 Esc，按键会被它吃掉，
  // 下面的「定时规则」抽屉留着不关（每日 E2E 偶发卡在这一步）
  await expect(page.getByRole("dialog")).toHaveCount(1);
  // 关掉下面的「定时规则」抽屉，回到干净的隧道页继续后面的写操作
  // （与下面 4.2 同因：Esc 偶发落在开层动画期间被吞，重试按键）
  for (let i = 0; i < 3; i++) {
    if ((await page.getByRole("dialog").count()) === 0) break;
    await page.keyboard.press("Escape");
    await page.waitForTimeout(400);
  }
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 行内有「连接 / 管理」两个按钮；来源限制与定时改由各自列的修改按钮维护
  const manage = async () => {
    await row().getByRole("button", { name: "管理", exact: true }).click();
    const drawer = page.getByRole("dialog").last();
    await expect(drawer).toContainText("管理隧道");
    return drawer;
  };

  // 2) 编辑：抽屉叠在「管理」抽屉上面，带出原值；只改名称，保存后两层一起关、列表刷新。
  //    来源规则已从编辑表单移除（改由「来源限制」列的修改按钮维护）
  let drawer = await manage();
  await drawer.getByRole("button", { name: "编辑", exact: true }).click();
  const edit = page.getByRole("dialog").last();
  await expect(edit.getByLabel("名称")).toHaveValue("e2e-ssh");
  // 类型是创建时定死的：编辑表单里没有「类型」字段（域名隧道多出可改的「协议」）
  await expect(edit.getByText("类型", { exact: true })).toHaveCount(0);
  await expect(edit.getByLabel("允许来源 CIDR")).toHaveCount(0);
  await edit.getByLabel("名称").fill("e2e-ssh-2");
  await edit.getByRole("button", { name: "保存", exact: true }).click();
  await expect(table).toContainText("e2e-ssh-2");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 2.5) 来源限制列的修改按钮 → 三态抽屉：选「白名单」→ 填 CIDR（提交时折算成
  //      allow_cidrs，deny 显式清空）
  await row().getByTestId("tunnels-policy-edit").click();
  const policy = page.getByRole("dialog").last();
  await policy.getByRole("radio", { name: "白名单", exact: true }).first().check();
  await policy.getByLabel("允许来源 CIDR").fill("10.0.0.0/8");
  await policy.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  // 三态映射落库：只写 allow_cidrs，deny_cidrs 为空
  const tunnelList = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/tunnels`)
  ).json();
  const saved = tunnelList.items.find((item: { name: string }) => item.name === "e2e-ssh-2");
  expect(saved.allow_cidrs).toBe("10.0.0.0/8");
  expect(saved.deny_cidrs).toBe("");

  // 2.6) 重开修改抽屉：IP 三态必须回显；国家三态加一条名单保存后再回显，且不改直接保存
  //      不会清空规则（初值走 dataExp + 提交回退，别退回「对象里塞表达式」）
  await row().getByTestId("tunnels-policy-edit").click();
  const policy2 = page.getByRole("dialog").last();
  await expect(policy2.getByRole("radio", { name: "白名单", exact: true }).first()).toBeChecked();
  await expect(policy2.getByLabel("允许来源 CIDR")).toHaveValue("10.0.0.0/8");
  await policy2.getByRole("radio", { name: "白名单", exact: true }).nth(1).check();
  const country = policy2.getByRole("combobox", { name: "允许国家 / 地区" });
  await country.fill("US");
  await page.getByRole("option", { name: "US", exact: true }).click();
  await policy2.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  const listUrl = `http://127.0.0.1:${PORT}/api/tunnels`;
  let savedRules = (await (await page.request.get(listUrl)).json()).items.find(
    (item: { name: string }) => item.name === "e2e-ssh-2",
  );
  expect(savedRules.allow_countries).toBe("US");
  expect(savedRules.allow_cidrs).toBe("10.0.0.0/8");

  await row().getByTestId("tunnels-policy-edit").click();
  const policy3 = page.getByRole("dialog").last();
  await expect(policy3.getByRole("radio", { name: "白名单", exact: true }).nth(1)).toBeChecked();
  await expect(policy3.locator(".v-chip")).toHaveText(["US"]);
  await policy3.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  savedRules = (await (await page.request.get(listUrl)).json()).items.find(
    (item: { name: string }) => item.name === "e2e-ssh-2",
  );
  expect(savedRules.allow_countries).toBe("US");
  expect(savedRules.allow_cidrs).toBe("10.0.0.0/8");

  // 3) 停用：确认框 → 状态变「已停止 / 已禁用」，「管理」抽屉里按钮变「启用」
  const renamed = () => table.locator("tbody tr", { hasText: "e2e-ssh-2" });
  drawer = await manage();
  await drawer.getByRole("button", { name: "停用", exact: true }).click();
  const confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("停用这条隧道？");
  await confirm.getByRole("button", { name: "停用", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  // 与新建时同理：PATCH 返回时监听器由 supervisor 异步关闭，`state` 要等它回写成
  // stopped；列表不自动轮询，所以先等后端状态收敛，再点工具栏「刷新」断言界面。
  await expect
    .poll(async () => {
      const list = (await (
        await page.request.get(`http://127.0.0.1:${PORT}/api/tunnels`)
      ).json()) as { items: { name: string; state: string }[] };
      return list.items.find((item) => item.name === "e2e-ssh-2")?.state;
    })
    .toBe("stopped");
  await table.getByRole("button", { name: "刷新", exact: true }).click();
  await expect(renamed()).toContainText("已停止");

  // 4) 删除：确认后行消失
  drawer = await manage();
  await drawer.getByRole("button", { name: "删除", exact: true }).click();
  const drop = page.getByRole("alertdialog");
  await expect(drop).toContainText("删除这条隧道？");
  await drop.getByRole("button", { name: "删除", exact: true }).click();
  await expect(table).toContainText("还没有隧道");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 5) 域名隧道（19 册 / ADR-019）：选「域名（HTTP / HTTPS）」→ 出现域名与协议（默认 both）
  //    → 创建成功、列表显示「域名」→ 编辑抽屉改协议并回显/落库
  await page.getByRole("button", { name: "新建隧道", exact: true }).click();
  const domain = page.getByRole("dialog").last();
  const domainKind = domain.locator(".v-select").nth(1);
  await domainKind.locator(".v-field").click();
  await page.locator(".v-overlay-container .v-list-item", { hasText: "域名（HTTP / HTTPS）" }).first().click();
  await expect(domain.getByLabel("域名", { exact: true })).toBeVisible();
  // 协议下拉（默认「两者都接受」）出现：弹窗 v-select 依次 客户端(0) / 类型(1) / 协议(2) / PROXY(3)
  const domainProtocol = domain.locator(".v-select").nth(2);
  await expect(domainProtocol).toBeVisible();
  await domainProtocol.locator(".v-field").click();
  await expect(page.locator(".v-overlay-container .v-list-item")).toHaveCount(3);
  // 默认选中「两者都接受」（点一次关闭下拉，保留默认）
  await page.locator(".v-overlay-container .v-list-item", { hasText: "两者都接受" }).first().click();
  // 客户端选第一项（远程选项）
  await domain.locator(".v-select .v-field").first().click();
  await expect(page.locator(".v-overlay-container .v-list-item").first()).toBeVisible();
  await page.locator(".v-overlay-container .v-list-item").first().click();
  await domain.getByLabel("隧道名称").fill("e2e-domain");
  await domain.getByLabel("内网地址").fill("127.0.0.1");
  await domain.getByLabel("内网端口").fill("22");
  await domain.getByLabel("公网端口").fill("18777");
  await domain.getByLabel("域名", { exact: true }).fill("e2e.example.com");
  await domain.getByRole("button", { name: "创建", exact: true }).click();
  const domainRow = () => table.locator("tbody tr", { hasText: "e2e-domain" });
  await expect(domainRow()).toContainText("域名");
  await expect(domainRow()).toContainText("127.0.0.1:22");
  // 域名隧道的公网地址用绑定域名（域名:端口）；隧道列副行不再拼 SNI
  await expect(domainRow()).toContainText("e2e.example.com:18777");
  await expect(domainRow()).not.toContainText("SNI");

  // 编辑抽屉：域名只读回显、协议可改 → 保存后接口返回 protocol=http
  await domainRow().getByRole("button", { name: "管理", exact: true }).click();
  await page.getByRole("dialog").last().getByRole("button", { name: "编辑", exact: true }).click();
  const domainEdit = page.getByRole("dialog").last();
  await expect(domainEdit.getByLabel("域名", { exact: true })).toHaveValue("e2e.example.com");
  const editProtocol = domainEdit.locator(".v-select").first();
  await expect(editProtocol).toContainText("两者都接受");
  await editProtocol.locator(".v-field").click();
  await page.locator(".v-overlay-container .v-list-item", { hasText: "HTTP（按 Host）" }).first().click();
  await domainEdit.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  const domainList = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/tunnels`)
  ).json();
  const savedDomain = domainList.items.find((item: { name: string }) => item.name === "e2e-domain");
  expect(savedDomain.protocol).toBe("http");

  // 重开编辑抽屉回显改后的协议
  await domainRow().getByRole("button", { name: "管理", exact: true }).click();
  await page.getByRole("dialog").last().getByRole("button", { name: "编辑", exact: true }).click();
  const domainEdit2 = page.getByRole("dialog").last();
  await expect(domainEdit2.locator(".v-select").first()).toContainText("HTTP（按 Host）");
  await domainEdit2.getByRole("button", { name: "取消", exact: true }).click();
  // 关掉下面的「管理」抽屉
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // 收尾：删除域名隧道，回到空列表
  await domainRow().getByRole("button", { name: "管理", exact: true }).click();
  await page.getByRole("dialog").last().getByRole("button", { name: "删除", exact: true }).click();
  await page.getByRole("alertdialog").getByRole("button", { name: "删除", exact: true }).click();
  await expect(table).toContainText("还没有隧道");
  await expect(page.getByRole("dialog")).toHaveCount(0);
});

// P2 第三刀：接入点的增删改与手动重载。
// 接入点写接口返回的是「重载报告」，是否真的在听以状态列（running / stopped）为准——
// 所以这里每一步都核对表格里的状态，而不是只看「保存成功」的提示。
test("接入点写操作：新建 → 编辑 → 停用/启用 → 删除 → 重载监听", async ({ page }) => {
  await login(page);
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
  const confirm = page.getByRole("alertdialog", { name: "停用这个接入点？" });
  await expect(confirm).toContainText("停用这个接入点？");
  await confirm.getByRole("button", { name: "停用", exact: true }).click();
  await expect(row()).toContainText("已停用");
  await row().getByRole("button", { name: "启用", exact: true }).click();
  await expect(row()).toContainText("生效中");

  // 4) 删除：确认后行消失
  //    1.9.6 的图层壳（VLayerOverlay）在关闭后最多保留 300ms 才从 DOM 摘除
  //    （离场动画），上一步的确认框可能还在离场，所以按标题定位、不用裸 role
  await row().getByRole("button", { name: "删除", exact: true }).click();
  const drop = page.getByRole("alertdialog", { name: "删除这个接入点？" });
  await expect(drop).toContainText("删除这个接入点？");
  await drop.getByRole("button", { name: "删除", exact: true }).click();
  await expect(table).not.toContainText("e2e-port");
  await expect(table).toContainText("default");

  // 5) 重载监听：不确认直接请求，成功提示说明失败项看状态列
  //    （与刷新 / 新增 / 换握手路径同在表格工具栏一行，不再是独立的页头动作行）
  await page.getByRole("button", { name: "重载监听" }).click();
  await expect(page.getByText("已按当前配置重建监听")).toBeVisible();
});

// 设置页：每张卡一张表单、PATCH 只送该卡字段；口令一致性的本地校验不发请求。
// 之前在调试脚本里验过，正式化时同时盯住「数值以字符串进出」这条——
// number 组件会把空初值变成 0，这里必须还是 input-text。
test("设置页写操作：改日志保留生效；口令两次不一致被本地拦住", async ({ page }) => {
  await login(page);
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/settings`);
  // 竖向标签页（与安全策略页同款）：切到「日志与 UDP」再操作卡片
  await page.getByRole("tab", { name: "日志与 UDP", exact: true }).click();
  const logs = page.getByTestId("settings-logs");
  await expect(logs).toBeVisible();

  // 保存后 onSuccess 会 refreshPage（重新拉页面 Schema，竖向标签页回到首项），
  // 每次保存都要等刷新完成、再重新点目标标签，否则会点到正在卸载的旧节点。
  const waitPageRefresh = () =>
    page.waitForResponse(
      (r) =>
        r.url().includes("/api/ui/pages/settings") && r.request().method() === "GET" && r.ok(),
    );

  // 1) 改一项：保存 → 接口里能读回新值（字符串进出，服务端是唯一裁决者）
  await logs.getByLabel("连接日志保留（天）").fill("5");
  const logsRefreshed = waitPageRefresh();
  await logs.getByRole("button", { name: "保存", exact: true }).click();
  await expect(page.getByText("设置已保存").first()).toBeVisible();
  await logsRefreshed;
  const settings = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/settings`)
  ).json();
  expect(settings.items.log_retention_days).toBe("5");

  // 1.5) 命令通道开关：新标签页、默认关 → 开启保存 → 读回 → 改回关
  const commands = page.getByTestId("settings-commands");
  const selectCommandSwitch = async (label: string) => {
    await page.getByRole("tab", { name: "命令通道", exact: true }).click();
    await expect(commands).toBeVisible();
    await commands.locator(".v-select .v-field").click();
    await page.locator(".v-overlay-container .v-list-item", { hasText: label }).first().click();
    const saved = page.waitForResponse(
      (r) => r.url().endsWith("/api/settings") && r.request().method() === "PATCH",
    );
    const refreshed = waitPageRefresh();
    await commands.getByRole("button", { name: "保存", exact: true }).click();
    expect((await saved).ok()).toBe(true);
    await refreshed;
  };
  await selectCommandSwitch("开启");
  let settingsAfter = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/settings`)
  ).json();
  expect(settingsAfter.items.commands_enabled).toBe("1");
  await selectCommandSwitch("关闭");
  settingsAfter = await (
    await page.request.get(`http://127.0.0.1:${PORT}/api/settings`)
  ).json();
  expect(settingsAfter.items.commands_enabled).toBe("0");

  // 2) 口令卡：两次输入不一致 → 字段规则在浏览器里拦住，不产生任何请求
  const posts: string[] = [];
  page.on("request", (r) => {
    if (r.method() === "POST") posts.push(r.url());
  });
  await page.getByRole("tab", { name: "修改口令", exact: true }).click();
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
  await login(page);
  await expect(page.getByText("近 24 小时流量")).toBeVisible();

  await page.goto(`http://127.0.0.1:${PORT}/#/security`);
  const clearOverrides = page.getByTestId("security-clear-overrides");
  // 控制段在竖向标签页里：先切到「容量上限」
  const openCapacity = async () => {
    await page
      .getByTestId("security-tabs")
      .getByRole("tab", { name: "容量上限", exact: true })
      .click();
    const capacity = page.getByTestId("security-capacity");
    await expect(capacity).toBeVisible();
    return capacity;
  };
  // 保存容量卡的一项：先等本次 PATCH 落定再断言提示与读回。
  // 成功提示条会停留数秒，连续两次保存时上一条「策略已保存」还在页面上，
  // 只等文案会在 PATCH 返回前就通过，紧接着的 GET 读到旧值（CI 曾偶发 600≠500）。
  const saveCapacity = async (value: string) => {
    const capacity = await openCapacity();
    await capacity.getByLabel("客户端总数").fill(value);
    const saved = page.waitForResponse(
      (r) => r.url().endsWith("/api/security") && r.request().method() === "PATCH",
    );
    await capacity.getByRole("button", { name: "保存", exact: true }).click();
    expect((await saved).ok()).toBe(true);
    await expect(page.getByText("策略已保存").first()).toBeVisible();
  };

  const readSecurity = async () =>
    (await page.request.get(`http://127.0.0.1:${PORT}/api/security`)).json();

  // 1) 改一项（balanced 基线 500）→ 显式覆盖进 overrides，清覆盖按钮出现
  await saveCapacity("600");
  let security = await readSecurity();
  expect(security.effective.max_clients).toBe(600);
  expect(security.overrides.max_clients).toBe(600);
  expect(security.override_keys).toContain("max_clients");
  await expect(clearOverrides).toBeVisible();

  // 2) 改回基线值 → 服务端归一化把它并进 reset，覆盖消失（继承语义在浏览器里只表现为「填回基线」）
  await saveCapacity("500");
  security = await readSecurity();
  expect(security.effective.max_clients).toBe(500);
  expect(security.overrides.max_clients).toBeUndefined();
  expect(security.override_keys).not.toContain("max_clients");

  // 3) 再造一个覆盖 → 页头「清除全部覆盖」确认后回到基线，按钮随 override_keys 消失
  await saveCapacity("600");
  await expect(clearOverrides).toBeVisible();
  await clearOverrides.click();
  const confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("清除全部覆盖？");
  await confirm.getByRole("button", { name: "清除覆盖", exact: true }).click();
  await expect(page.getByText("已回到预设基线").first()).toBeVisible();
  security = await readSecurity();
  expect(security.effective.max_clients).toBe(500);
  expect(security.override_keys).toEqual([]);

  // 4) 切预设走弹窗：先造一个覆盖 → 「切换预设」→ 选 strict + 勾「同时清除全部覆盖」
  //    → 提交后 preset 变了、覆盖也归零（clear_overrides 由服务端展开成 reset）
  await saveCapacity("600");
  await page.getByTestId("security-switch-preset").click();
  const presetDialog = page.getByRole("dialog").last();
  await expect(presetDialog).toContainText("切换安全预设");
  await presetDialog.getByText("strict — 只放行加密接入，白名单强制").click();
  // checkbox 点容器中心不切换（中心落在空白处），要点 label 文本
  await presetDialog
    .getByTestId("security-clear-on-switch")
    .getByText("同时清除全部覆盖", { exact: true })
    .click();
  await presetDialog.getByRole("button", { name: "切换预设", exact: true }).click();
  await expect(page.getByText("预设已切换").first()).toBeVisible();
  security = await readSecurity();
  expect(security.preset).toBe("strict");
  expect(security.effective.max_clients).toBe(500);
  expect(security.override_keys).toEqual([]);

  // 5) strict 下放宽（基线并发流 1024 → 99999）→ 422，表单默认展示服务端 message
  const capacity = await openCapacity();
  await capacity.getByLabel("单客户端并发流").fill("99999");
  await capacity.getByRole("button", { name: "保存", exact: true }).click();
  await expect(
    page.getByText(/strict 下不能超过基线 1024/).first(),
  ).toBeVisible();
});

// 配置快照：差异预览（服务端算好给行）+ 回滚（确认后精确恢复）。
// 放在最后一条：回滚会改配置，前面的用例不受影响。
test("配置快照：差异预览与回滚", async ({ page }) => {
  await login(page);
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