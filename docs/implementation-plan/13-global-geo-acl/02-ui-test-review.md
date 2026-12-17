# 第四梯队设计 · 全局来源国家黑白名单（global + per-tunnel 两级） · 分册二：管理面、测试与复审（§9–§15）

> 所属索引：[13-global-geo-acl.md](../13-global-geo-acl.md)（本分册收录 §9–§15）

## 9. 管理面与 UI

### 9.1 API

- `GET /api/security`：`effective` / `overrides` 自动带两字段。
- `PATCH /api/security`：接受两字段；`reset: ["allow_countries"]` 恢复为空（宏生成的 `clear`）。
- 语义细节：`null` = **不修改**（serde `Option`），清空必须传 `""`。UI 与文档口径一致，
  否则用户会遇到「清空不了」——与 `05-security.md` §8.12.7 已记的同类坑对齐。
- 校验顺序：白名单 → 反序列化 → 归一（对合并后的值）→ 数值校验 → **库可用性**
  （含国家字段时）→ 落库 → `Security::reload`（重建 `GlobalGeo`，代际 +1）→ 审计。
- 已知副作用：`Security::reload` 会清空 fail2ban 状态。改一次国家名单顺手解封所有 IP——
  既有行为，本次不改，写入文档。

### 9.2 UI

- 「安全策略」新增分组「来源与国家」，复用隧道表单的 `ruleEditor("countries")`
  （不限 / 仅允许 / 拒绝 + 快捷国家码 chips），说明：「全局是下限，隧道只能更严；留空不限制」。
- **实现成本要预留**：安全策略页的字段模型是「一字段一键」（`draft` / `overrides` /
  `reset` / `strictConflict` 全按单键写），国家名单是**一对键**。推荐渲染成字段循环之外的
  独立块（改动面最小），不要动通用字段模型。
- 隧道表单：全局非空时，空值提示由「不按国家/地区限制」改为「继承全局（当前：仅允许 CN）」；
  列表摘要同样标「（继承全局）」。
- 安全策略页顶部给生效摘要，避免「全局只在别处生效、这页看不见」。

### 9.3 交集为空的处理

「全局 allow」与「隧道 allow」都非空且交集为空时：**不拒绝写入**，响应带 `warnings: [...]`，
UI 出黄条；`frl tunnel list` 追 `(与全局无交集)`。

理由：全局是逐批收紧的对象，管理员常「先设全局 → 再逐条调隧道」；`422` 会把中间态判成错误，
逼人先放宽全局（更危险）。运行期仍是 fail-closed（全拒），不会误放行。

## 10. 测试

**单元测试**

- 合成穷举 4×4 = 16 格，含 `Local` / `Unknown` 两行；随机 1 万 IP 的等价性
  （`compose.decide` ≡ `G.decide && T.decide`）。
- 边界：`allow ∩ allow = ∅` 不得退化为 `open`；`deny_all` 传染；一侧 allow 空取另一侧。
- 比特集：`XK`、`ZZ` 拒绝、小写归一、索引不越界（676 位上限）。
- **R1 回归**：隧道两级都空 → 写全局 deny → 首个连接被拒（防 `gate_open` 越过代际）。
- **R6 回归**：重建读取顺序不变量（先规则后代际的陈旧缓存必须构造不出来）。
- **R5 回归**：库热重载（GeoIndex 代际 +1）后，IP 缓存/合成结果不得沿用旧国家结论。
- 配置：非法码 422、小写落库大写、`reset` 清空、`null` 不修改、`strict` 不因国家字段报错、
  **非法码不得让 `Settings` 其它字段回落基线**（§3.2）。
- 快照：导出含两字段；导入缺字段 = 空；`admin` 回滚后 `Security::Loaded` 与库一致（R4）。
- 归属：全局拒与隧道拒分别只增对应计数（R3）。

**e2e（`geo-e2e.sh` 扩 4 例）**

1. 全局 `deny_countries=XK` + 隧道空：TCP/UDP 均拒，`frl_geo_global_denied_total` 增长。
2. 全局 `allow_countries=XK` + 隧道 `allow_countries=CN`：拒（交集空），隧道列表带标注。
3. 全局 `allow_countries=XK` + 隧道空：TCP/UDP 正常转发（继承）。
4. 全局 `deny_countries=XK` + 隧道 `allow_countries=XK`：仍拒；清空全局后同一隧道立即放行
   （热生效，覆盖 R1）。

**回归**：`cargo test --all` 不低于当前 287 passed / 6 ignored；`tcp-e2e.sh` /
`access-point-e2e.sh` / `local-e2e.sh` 逐字通过（两级都空 = 零行为变化）。

## 11. 实施顺序（每步可独立合入）

> **2026-12-13：P0–P3 全部落地**，门禁 `cargo fmt/clippy/test --all` 通过（服务端用例 166），
> `tests/e2e/geo-e2e.sh` 增加全局名单四例（含「拒绝必须写日志」「交集为空返回 warnings」）。

1. **P0 · 编译模型（无行为变化）**：`geo.rs` 增 `Class` / `CountrySet` / `CompiledRule` /
   `compose` / `classify` / `generation()`；`SourcePolicy` 改持 `Arc<CompiledRule>`
   （`new()` 签名不变，默认挂 open 的 `GlobalGeo`，supervisor 用 `with_global()` 注入；
   `gate()` 签名不变，单测只需默认句柄）。16 组合与等价性用例；此时全局恒 open。
2. **P1 · 配置面**：`Patch`/`Settings` 两字段 + 基线 + 宏清单 + 写入归一（不动 `validate`）+
   `patch_security` 库可用性 422 + `main.rs::geo_configured` 扩全局 + `Security::GlobalGeo`
   + 审计 + **`snapshots::rollback` 补 `security.reload`（R4）**。
3. **P2 · 执行面与性能**：`SourcePolicy` 合成缓存（不变量 A/B）+ `gate()` / UDP 接入
   + 归属指标 + UI（安全策略分组、隧道表单文案、warning）；`udp-bench` 量一轮，
   据此决定是否上 §6.6 的 IP 缓存。
4. **P3 · 验收与文档**：`geo-e2e.sh` 四例、`05-security.md` §8.12.4/8.12.5、
   `11-geo-ip-acl.md` 的 D6 改为「已实施，见本文」、`deployment.md`（两个库文件都要放）、
   变更记录、`AGENTS.md` 概述一句。

## 12. 决策记录

| 编号 | 决策 | 结论与理由 |
| --- | --- | --- |
| D1 | 两级关系 | **AND**（deny 并集 / allow 交集）；隧道不能放宽全局 |
| D2 | 配置存放 | `settings.security`；不进 `SETTING_KEYS`、不加列/迁移 |
| D3 | 是否物化继承 | 不物化；全局变更只改一处，物化要批量改行、制造快照噪声 |
| D4 | 判定次数 | 一次分类 + 合成后的单条规则；禁止两级各查一次库 |
| D5 | 缓存策略 | MVP 只做「代际缓存合成」，不做 IP 缓存；由 `udp-bench` 数据决定第二阶段 |
| D6 | 交集为空 | 允许写入 + warning，运行期 fail-closed |
| D7 | 预设基线 | 三个预设一律空；`strict` 不强制开启、不参与收紧校验 |
| D8 | 指标 | 保留 `geo` 单一丢弃原因，新增 `scope=global` 计数，不扩 `DropReason` |
| D9 | 校验分层 | 写入严格（422）、加载不解析、运行期 `deny_all`；**不进 `Settings::validate`** |
| D10 | 例外机制 | 本期不做；若业务确需「某隧道豁免全局」，加 `tunnels.geo_exempt`（布尔、默认 false、审计必带），**不做 per-tunnel override** |

**被否决的方案**

| 方案 | 否决理由 |
| --- | --- |
| 隧道覆盖全局（有配置即替换） | 单条隧道就能绕过合规下限，「全局禁止」退化成建议 |
| 三态开关（inherit / override / off） | 语义、UI、测试成本翻倍；例外需求用 D10 的布尔更可控 |
| 全局默认值 + 后台批量写各隧道 | 违背「一处生效」，且制造快照噪声与并发冲突 |
| 每次判定现算合成 | 解决不了「每包算一次」，还白付位运算 |
| 把全局名单下发客户端 | 服务端单侧准入；下发平白改 wire 与 `PROTO_VER` |
| 会话级 `(gen, allowed)` memo（v1） | 只加速被放行的既有会话，拒绝洪水无收益（§6.6） |

## 13. 风险与对策

| 风险 | 对策 |
| --- | --- |
| 误配全局 allow 导致全站不可达 | 生效摘要 + `frl_geo_global_denied_total` 告警 + 回滚路径；文档给「先 deny 后 allow」的推荐流程 |
| 全局 allow 非空但只放了 v4 库 → IPv6 全拒 | `frl geoip status` 在 `v6_rows=0` 时显式告警；部署文档写明两份文件都要放 |
| 非法国家码导致全局 fail-closed 全断 | 只影响该维度、`error!` 告警、`frl geoip status` 显示解析错误；写入侧已 422 |
| 交集为空的隧道「静默全拒」 | 写入 warning + 列表标注 + e2e |
| 全局变更在存量 TCP 上「看起来没生效」 | 与隧道规则同语义；UI 与文档写明「只影响新连接 / UDP 下一包」 |
| 代际顺序写错导致规则永不生效 | 不变量 A/B + 两条回归用例（§10 R1/R6） |
| 改国家名单顺手清空 fail2ban 封禁 | 既有行为，文档写明；如需保留另立议题 |
| 位集索引越界 | `Country::parse_shape` 已保证两位大写字母；`CountrySet::set` 越界忽略 + `debug_assert` |

## 14. 复审记录（v1 → v2）

| 编号 | 级别 | v1 的问题 | 修正 |
| --- | --- | --- | --- |
| R1 | P1 必错 | 热路径先判 `gate_open` 再比代际 → 「先两级都空、后配全局」时全局完全不生效 | 顺序改为「代际 → open」，写入不变量 A + 回归用例 |
| R2 | P1 安全 | 国家码校验塞进 `Settings::validate()` → 加载期一个错码触发 `load_from_db` 整体回落基线，全局名单与其它收紧字段被静默清空（放宽） | 校验拆三段：写入 422、加载不解析、运行期 `deny_all`（§3.2） |
| R3 | P1 观测 | 合成后单一 `decide` 丢失「谁拦的」 | 拒绝路径再求一次全局规则做归属（§8） |
| R4 | P1 生效性 | `snapshots::rollback` 只通知隧道，不重载 `Security` → 回滚后全局名单不生效 | 回滚后补 `security.reload`（顺带修既有安全策略回滚缺口） |
| R5 | P2 正确性 | IP 缓存只认规则代际，库热重载后沿用旧国家结论 | 缓存键含 `(规则代际, GeoIndex 代际)`，暴露 `GeoStore::generation()` |
| R6 | P2 并发 | 重建若「先读规则、后读代际」，把旧规则钉在新代际上且永不纠正 | 不变量 B（先代际后规则）+ 用例 |
| R7 | P2 性能论点 | 会话 memo 只服务被放行的会话，拒绝洪水无收益 | 降级为可选「有界 IP→判定 缓存（含负结果）」，由压测定去留（§6.6） |
| R8 | P2 可用性 | 全局 allow + 只放 v4 库 → 所有 IPv6 被拒且没人知道为什么 | `frl geoip status` / UI 在 `v6_rows=0` 时告警；部署文档写明 |
| R9 | P3 UI | 安全策略页字段模型是单键，国家名单是一对键 | 渲染成字段循环之外的独立块，不改通用模型（§9.2） |
| R10 | P3 API | `null` = 不修改，无法表达清空 | 明确「清空传空串」，与 §8.12.7 同类坑对齐（§9.1） |
| R11 | P3 快照 | `PATCH /api/security` 只 `set_setting`，不递增 revision，变更不进快照序列 | 记录为待议：是否让安全策略变更也走 `record_config`（会带来 revision 噪声） |
| R12 | P3 副作用 | `Security::reload` 清空 fail2ban | 既有行为，文档写明，本次不改 |
| R13 | P1 并发（v3） | v2 §6.4 规定 `rebuild` 写序为 `effective → stamp → gate_open`；`stamp` 先落会让读者「新代际 + 旧 `open=true`」→ 放行一切 | 写序改为 `effective → gate_open → stamp`（`stamp` 用 `Release`、读侧 `Acquire`），并在 `policy.rs::rebuild` 的注释里写死 |
| R14 | P1 可观测（v3） | 被拒来源只打 `debug`：生产默认级别下**零记录**，事后无法回答「谁被拦了、谁拦的」 | 首条 `warn` + 每 60s `info` 汇总（`DenyLog`，CAS 节流），并把 `scope`/`country`/`cause` 一并带出 |

## 15. 实现偏差（v3 落地时与设计稿的三处差异）

| 项 | 设计稿 | 实际 | 原因 |
| --- | --- | --- | --- |
| `frl_geo_gate_open` 指标 | §8 列为新增 | **未实现** | 它需要遍历所有隧道统计「有谁在判定」，管理面每次抓取都做一遍没有收益；判断「改完是否生效」用 `frl_geo_rule_generation` + `frl_geo_global_denied_total` 更直接 |
| 隧道列表标「（继承全局）」 | §9.2 | **未做**：只在隧道表单的「不限」提示里写明「仍受全局名单约束」 | 列表页要为此多拉一次 `/api/security`；语义已由安全策略页的生效摘要覆盖 |
| 交集为空的告警 | §9.3 写入即告警（两侧写入口都算） | **只做了全局侧**：`PATCH /api/security` 返回 `warnings` 列出冲突隧道 | 隧道侧要读全局名单再比一次，且管理员「先建隧道、后设全局」的顺序下隧道侧告警价值低；全局侧一次能看全 |
| 拒绝日志 | §8 只写「来源类拒绝仍 debug」 | 改为首条 `warn` + 每 60s `info` 汇总（§8 / R14） | 生产默认级别下 `debug` 等于零记录，事后无法归因 |
