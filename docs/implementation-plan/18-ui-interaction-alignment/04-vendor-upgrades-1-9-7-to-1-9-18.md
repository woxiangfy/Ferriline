# 18 · 管理面交互对齐轮（二）· 分册四：Budding 1.9.7–1.9.18 升级（§20–§23）

> 所属索引：[18-ui-interaction-alignment.md](../18-ui-interaction-alignment.md)（本分册收录 §20–§23）

## 20. 上游 1.9.7 / 1.9.8 升级与外壳精简（2026-12-22）

- **同步**：1.9.6 → 1.9.8，`VENDOR_CACHE_KEY = "1.9.8"`；1.9.7 图标 83 → 85、`props.items` 迁入节点数据域（`dataExp.items` / `data.items` / `source`，单测 `page_schemas_do_not_use_legacy_props_items` 防回流）；1.9.8 新增 `tree-view` / `bulkActionsVisibleOn` / `selectable`，无破坏性迁移。当时按版本目录落盘，现行已平铺（见 §22）。
- **外壳 558 → 276 行**：流量图 / 运行时长 / 定时摘要 / 日志结果改服务端 Schema；`/api/stats/traffic` 补零并给 `ts_ms` / `totals`；收回导出 / 剪贴板补丁，仅留 9 个 helper 与请求适配（见 `docs/changes/2026-12-22.md`）。

## 21. 上游 1.9.9–1.9.11 升级：外壳 116 行（2026-12-23）

- **同步**：1.9.8 → 1.9.11，`VENDOR_CACHE_KEY = "1.9.11"`；落地默认请求结构化错误、`bytes` / `ago`、`ARRAY_MAP` / `WHERE` / `CONCAT_WS` / `OBJECT_JOIN` / `SPLIT`、`assetVersion` 自动继承、主题预设；移除未使用的 `loop` / `service`。见 16 册 §5.1。
- **外壳 276 → 116 行**：删 8 个展示 helper、`requestWithMessage` / `platform`、显式 `css` 与 Pack 版本；页面改用内置过滤器 / 表达式；`switch` 去 `hint`、`persistentHint` 限 9 个文本族、`confirm` 配色改 `info`。校验：MCP 12 份 Schema 全 OK、`cargo test --all` 526 passed（`docs/changes/2026-12-23.md`）。

## 22. 上游 1.9.12–1.9.16 升级（2026-12-25）

- **同步**：1.9.11 → 1.9.16，`VENDOR_CACHE_KEY = "1.9.16"`，`@budding/kernel 1.5.0 → 1.5.2`；本仓库外壳与页面 Schema 无需改动：1.9.12 调整 `createUi().setup` 的呈现壳装配（`page` / `embed` 行为不变），1.9.13–1.9.15 为未使用的 `transfer` / `tree-view` 增强，1.9.16 升级 vue / vuetify / office Pack 并修正日期控件 ARIA（无 Schema 字段变化）。
- **产物**：`assets/ui-vendor/` 平铺、只留当前一份（旧版本目录已删），原地覆盖为 1.9.16 的 8 个上游文件 + 重算 `SHA256SUMS`：`budding.js` 1 221 038 B、`budding.css` 620 497 B、图标 3 件（json 仅 version 变，85 字形）、`packs/echarts.mjs` 837 330 B（manifest 同步）、`README.txt`。
- **校验**：上游 MCP `validateSchema(strict: true)` 12 份（外壳、登录页与十个页面）全 `ok: true`、`issues = []`、`catalogVersion = "1.9.16"`；门禁见 `docs/changes/2026-12-25.md`。

## 23. 上游 1.9.17–1.9.18 升级（2026-12-27）

- **同步**：1.9.16 → 1.9.18，`VENDOR_CACHE_KEY = "1.9.18"`，`@budding/kernel 1.5.2 → 1.5.3`；两版均为纯增量（`breaking = 0`）：1.9.17 新增表单树选择控件 `tree-select`，1.9.18 新增容器型数组字段 `repeater`、字段数组长度规则 `minItems` / `maxItems` 与相关 SDK 导出；本仓库外壳与页面 Schema 无需改动。
- **产物**：`assets/ui-vendor/` 原地覆盖 8 个上游文件并重算 `SHA256SUMS`：`budding.js` 1 251 526 B（+30 488）、`budding.css` 628 647 B（+8 150）、图标子集 85 → 86 字形（新增 `mdi-menu-up`；`budding-icons.css` 4 907 B、`.woff2` 4 088 B、`.json` 8 782 B）、`packs/echarts.mjs` 837 330 B 与 manifest 与 1.9.16 逐字节相同、`README.txt` 版本号更新。
- **校验**：`sha256sum -c assets/ui-vendor/SHA256SUMS` 8 项全 OK；`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings` 通过；`cargo test --all` 589 passed / 7 ignored（与升级前持平）。未起服务、未跑 Playwright。
