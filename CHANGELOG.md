# 更新日志

格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循语义化版本。
逐日实现细节与验证数据见 [`docs/changes/`](docs/changes/)；发版流程、产物与校验见
[`docs/release-checklist.md`](docs/release-checklist.md)。

## [Unreleased]

### 新增

- **命令通道（ADR-018 / 14 册，迁移 `0007_command_logs.sql`）**：服务端管理面向在线客户端
  提交 argv 命令并取回终态，**最多一次、同客户端单在途**。
  - wire：`Hello` / `HelloAck` 新增可选 `caps`（v1 仅 `command.v1`，交集协商）；新增消息
    type 10 `Command`、11 `CommandAccepted`、12 `CommandResult`（不升 `PROTO_VER`、不加流类型）；
    `frameio` 写侧补齐按消息类型的载荷上限校验。
  - 服务端：会话槽记录实际加密与会话能力，仅「在线 ∧ 加密 ∧ `command.v1`」最早建立的会话
    可下发；新增 `command_hub.rs`（原子受理、看门狗 `timeout_ms+5s` 置 `timeout`、30s 内迟到
    结果改判 `late=1`、会话收尾/入队失败/启动恢复置 `lost` 且不换会话补发）；REST
    `POST /api/clients/{id}/commands`（202）/ `GET /api/commands/{id}` /
    `GET /api/clients/{id}/commands`（历史不含输出文本）；`GET /api/clients` 增
    `command_ready` 与 `command_block_reason`；设置项 `commands_enabled`（默认 `0` 热生效）、
    客户端策略字段 `commands_disabled`（只能收紧）；`command_logs` 固定保留 30 天并入
    `connlog::prune_expired`；下发与终态记审计。
  - 客户端：`frlc.toml` 顶层 `[commands]`（`enabled=false` / `max_timeout_ms=300000` /
    `allow=[]`，`--check-config` 展示）；argv 直接 exec 不经 shell；每流头尾各保留 16 KiB
    并按 UTF-8 边界收缩、`omitted_bytes` 精确；超时终止并回 `timeout` 带已输出内容；断连取消
    并丢结果；内置 `@restart`（先回 `ok` 再重启自身重连）与 `@reboot`（非权限回
    `failed{permission_denied}`）；拒绝顺序固定 `insecure → disabled → busy → invalid_args /
    unknown_builtin → not_allowed`。
  - 管理面 UI：客户端页「命令」入口（就绪可用 / 否则置灰并说明原因）、命令弹窗（本地引号
    分词 `splitArgv`、二次确认的「重启客户端」「重启主机」、轮询到终态展示输出与截断、历史表
    `lost` 固定文案「结果未知，未重试」且颜色区别于 `failed`）；策略表单「禁止命令下发」；
    设置页「命令通道」标签页。
  - 测试：proto / 客户端 / 服务端新增单测；`tests/e2e/command-e2e.sh`（端口 18092 / 18450）
    纳入每日 e2e；`tests/ui/sdui.spec.ts` 补设置开关、策略勾选与置灰入口用例。

### 兼容性

- wire 小版本演进：新字段一律可选缺省（旧端忽略 `caps` 与 type 11/12；老客户端不声明
  `command.v1` 则永不收 type 10）。
- 新迁移 `0007_command_logs.sql`；新设置键 `commands_enabled` 缺省关闭；策略新字段
  `commands_disabled` 缺省 false；客户端配置新增顶层 `[commands]`（缺省关闭）。
- 测试基线：Windows 634 passed / 7 ignored（frl 417 / 1 ignored、frl-proto 75、frl-service 17、
  frl-transport 50 / 6 ignored、frlc 75）。

## [0.1.26] - 2027-01-01

### 变更

- **隧道写入收敛为 `patch_tunnel` 单事务单入口**：`patch_tunnel` 在 `BEGIN IMMEDIATE`
  事务内完成「读当前行 → 合并全部字段并校验 → 一条 UPDATE 写回」，任一校验失败随事务整体
  回滚，不再存在写阶段半更新；六个仅内部使用的细粒度写入口与 CAS 重试循环一并删除，
  管理面写失败时不再触发 `notify_as`。不改 REST 契约与库表结构。
- **内部原语收敛**：
  - 时间展示统一走 `crates/server/src/timefmt.rs`（UTC / 本地 / ISO / 短格式四种），
    越界时间戳兜底回显原始 `{ms}ms`（原静默显示当前时刻）；
  - 小写十六进制编码统一到 `frl_proto::hex::encode`，收敛五处手写实现，输出逐字节不变；
  - 日志级别 / 格式校验收敛到 `frl-service`，双端 `build.rs` 维持副本并加同源单测守门；
  - 设置键名集中到 `store::settings::keys`；接入点方式校验去重；品牌图标 data URI
    改为 `LazyLock` 缓存；`TunnelPatch` 专用写入口改用 `..Default::default()`。
- **`frl-transport` 收窄公开面**：删除无生产调用的 `relay` / `relay_limited` /
  `relay_limited_with_cancel` 包装，只保留生产入口 `relay_halves` 与
  `relay_halves_limited_with_cancel`；`Watchdog` 及其字段、`new_with_watchdog`、
  `inbound_depth` / `poll_count` 收为私有或 `#[cfg(test)]`。转发行为与字节结算不变。
- **`metrics.rs` 计数加固**：全部全局计数合并为 `Metrics` 单例；连接日志丢弃计数由展平
  `[AtomicU64; 9]` 改为按枚举轴定维的二维表（当前 3×3）并加编译期顺序断言；
  握手失败测试改前后快照差值断言。`/v1/metrics` 输出文本、指标名与标签不变。
- **管理面 UI**：侧栏品牌区补反白 logo 与版本号（`Ferriline v0.1.26`）；流量页「流量趋势」
  卡片改 flat 去外边框；`create_button` / `number_field` 上收 `parts.rs`；
  隧道页长表达式常量抽函数（生成的 Schema 逐字节不变）。
- **测试**：修复 UI 用例「隧道写操作」关抽屉前未等「新增规则」弹窗退场的 Esc 竞态
  （测试侧问题，非产品行为缺陷）。
- **文档与注释**：`docs/next-steps.md` 重新整理只留未完成项；设计 / 部署文档按代码现状纠错；
  `18-ui-interaction-alignment.md` §20–§23 拆为
  `18-ui-interaction-alignment/04-vendor-upgrades-1-9-7-to-1-9-18.md`，全部 Markdown 回到
  ≤ 30KB 且 ≤ 500 行红线内；`transport` / `store` 若干注释修正。

### 兼容性

- 无新增迁移、无 wire 变更、无新依赖、无配置 schema 变化；REST / CLI / UI 契约字段名不变。
- `frl-transport` 内部 crate，公开面收窄无兼容性义务。唯一运行期可观察差异是越界时间戳
  （实际不可达）回显 `{ms}ms`。
- 测试基线：Windows 608 passed / 7 ignored（frl 406 / 1 ignored、frl-proto 71、frl-service 17、
  frl-transport 49 / 6 ignored、frlc 65）。

## [0.1.25] - 2026-12-27

### 新增

- 管理面内嵌 Budding 运行时 1.9.16 → 1.9.18（`VENDOR_CACHE_KEY = "1.9.18"`，
  `@budding/kernel 1.5.2 → 1.5.3`）：图标子集 85 → 86 字形（新增 `mdi-menu-up`），
  上游新增 `tree-select`、`repeater`、`minItems` / `maxItems` 等增量能力；本仓库外壳与页面
  Schema 无需改动。`assets/ui-vendor/` 仍平铺、只留当前一份，升级时原地覆盖 8 个文件并重算
  `SHA256SUMS`；`/ui/vendor/*` 的 ETag 与外壳 `?v=` 随缓存键一起失效。

### 变更

- 管理面菜单顺序按运维链路调整为：总览 → 流量 → 客户端 → 隧道 → 接入点 → 安全策略 →
  API 令牌 → 连接日志 → 审计 → 配置快照 → 设置。
- 隧道页列展示调整：域名隧道（`kind=sni` 且域名非空）的「公网地址」改为 `绑定域名:公网端口`
  （「公网地址 / 目标」列、管理抽屉与「复制地址」统一读该字段）；「隧道」列副行只显示归属，
  不再拼接 `SNI` 域名；连接列副行由 `连接 N · 活动 M` 改为 `活动 / 总连接`（有丢弃时仍追加
  ` · 丢弃 N`），管理抽屉标签同步为「连接（活动 / 总数）」。

### 兼容性

- 无新增迁移、无 wire 变更、无新依赖；`/api/tunnels` 字段名不变，仅 `kind=sni` 行的
  `public_addr` 拼接口径改为域名地址（顶层 `public_host` 不变）。
- 测试基线：Windows 589 passed / 7 ignored（frl 393、frl-proto 70、frl-service 14、
  frl-transport 49、frlc 63）。

## [0.1.24] - 2026-12-27

### 新增

- **连接日志丢失加固**（`docs/implementation-plan/23-connlog-loss-hardening.md`）：
  - 写入由单队列改为 `denied / failed / ok` 三通道有界队列（容量 4096 / 2048 / 8192），
    各自满时**头丢保留最新**；达到刷盘阈值才唤醒写任务，积压 ≥200 条时逐通道各取 ≤200 条
    分别 `INSERT` 并连续排空，500ms 节拍写余量；单批失败丢弃并逐条计入 `write_failed`。
  - 新增计数指标：`frl_connlog_dropped_reason_total{class,reason}`（`class=ok|failed|denied` ×
    `reason=queue_full|writer_closed|write_failed`；HELP/TYPE 恒输出、样本只出非零）与
    `frl_audit_write_failed_total`（`Store::insert_audit` 单点计数，覆盖管理面 / 调度器 / 对外 API）。
    既有 `frl_connlog_dropped_total` 保留原名与无标签 counter，语义扩展为全部未入库路径，由 3×3 快照求和。
- **解码器确定性随机覆盖（测试）**：`crates/proto` 新增固定种子 SplitMix64 随机覆盖（4096 轮，
  长度边界与 `Ok` / 错误分类断言）与 `decode_udp_len` 全 16 位穷举（65,536 输入），+3 用例、零新依赖。

### 变更

- 调度器 `fire_schedule` 生效后先 `notify_as` 再写审计；审计写失败仅 `warn`，不再计入
  `frl_schedule_failed_total`、不触发退避，同一轮后续到期规则继续执行。
- 配置收紧：`frl.toml` 移除 `[admin] ui` 项（未知字段拒绝启动）；`frl.toml.example` /
  `frlc.toml.example` 注释精简（69→58 行 / 54→46 行），补 `geoip/` 目录与 `[admin].path` 约束说明。
- 文档：23 册实施状态与结果、03/15 册写入路径与指标口径、`performance-and-stability.md`
  §4.1/§4.2 与验证基线、`implementation-plan.md` 索引同步。

### 修复

- 服务关闭时连接日志整队单条 `INSERT`（最多 8,192 行 × 9 列 = 73,728 变量）超过 SQLite
  32,766 绑定变量上限，末批会整体写失败且无计数；现按 200 条分块刷盘，首块失败即停止并把余量
  计为 `write_failed`。
- 队列满由尾丢改为头丢保留最新；关停与入队同锁检查 `closed` 并加 Drop guard 兜底 panic，
  消除关停窗口静默丢失。

### 兼容性

- 无新增迁移、无 wire 变更、无 REST 路由 / JSON 字段与 UI 变更；无新依赖。
- `/metrics`：新增 `frl_connlog_dropped_reason_total` 与 `frl_audit_write_failed_total` 两个指标族；
  `frl_connlog_dropped_total` 名称与 counter 类型不变（HELP 改为全路径语义）。
- 配置：既有 `frl.toml` 若仍写 `ui = "sdui"` 会按未知字段拒绝启动，删掉该行即可；其余键不变。
- 测试基线：Windows 586 passed / 7 ignored（frl 390、frl-proto 70、frl-service 14、
  frl-transport 49、frlc 63）；Linux 588 passed / 7 ignored（多 2 条 Unix 专属用例）。

## [0.1.23] - 2026-12-27

### 新增

- **客户端多会话**（`docs/implementation-plan/22-client-multi-session.md`）：`frlc.toml` 的
  `[[server]]` 新增可选 `sessions`（默认 1、1..=16、按传输族计）；客户端对同一服务器同一传输族
  并行开 N 条会话（`Hello.slot`）。服务端新增普通设置项 `max_sessions_per_client`（默认
  `min(CPU 核数, 8)`、可配 1..=16、默认仍封顶 8），经 `HelloAck.max_sessions` 通告并限制新握手；
  `data_plane = round_robin` 时新流在槽位间轮转，默认 `primary_backup` 下其余会话只是热备。
  `/api/sessions` 增 `slot` 字段，`/api/settings` 顶层增 `max_sessions{default,effective}`，
  `frl setting list` 未设置时显示默认，设置页数据面卡新增「每客户端每传输族会话上限」；
  `frl setting set max_sessions_per_client N` 或管理面保存后下一次握手生效（调小只拒新槽位、
  不踢存量；调大靠重连或 300s 慢探测补齐；旧服务端缺该字段=0，客户端只开槽位 0）。
- **本机归属隧道 DNS 缓存**：新增服务端共享 `ResolveCache`（`tunnel/resolve.rs`，TTL 30s、
  上限 256 条、解析失败不缓存），本机归属隧道 TCP / UDP 拨号先查缓存，IP 字面量仍走快速路径。
- **UDP 回包缓冲按需增长**：新增 `frl_transport::udp_buf::DatagramRecvBuf`（初始 2 KiB，
  遇到超过当前上限的数据报丢弃该包并把上限翻倍至 65,507，不产生截断载荷），替换客户端 UDP
  下行与服务端本机归属 UDP 会话的 65 KiB 预置回包缓冲；成帧缓冲由预置 64 KiB 改为按需增长。

### 变更

- 服务端多会话注册表顶替键由 `carrier` 改为 `(实际协商承载所属传输族, slot)`（同槽位换承载也
  顶替、不同槽位/不同族共存、每客户端上界 32）；槽位超限握手在 `authorize` 后、写 `HelloAck`
  与任何在册副作用（`mark_enrolled` / `set_online` / `reset_health` / `insert`）前回
  `ErrorCode::LimitExceeded`（6），**不用** `ProtocolMismatch`，不建会话、不写在线与健康、
  不计 fail2ban。
- 客户端监督器改为「族监督（共享 `known_max` / `slot0_up` / 候选索引 / 阻塞态）+ 多槽位循环」：
  槽位 >0 需已知上限 > 槽位且槽位 0 在线才拨号，首次错开 `slot × 500ms`；仅 `slot == known_max`
  每 300s 至多探查一次；握手首帧 `LimitExceeded` 映射内部 `SlotLimited`（只降界、不换承载/地址、
  不发策略事件）；`AddressPolicy` 断开按地址级在线归零计数，网络失败类事件只由槽位 0 上报；
  任一槽位鉴权失败/协议不兼容即取消同族全部槽位并只上报一次。
- 数据面 `open_tunnel_stream` 坏会话重试上限 2 → 3（实际 `min(3, 可用会话数)`，最坏时延 ≤ 30s）。
- 管理面错误分类复用（`DomainError` / `classify_domain_error`）、隧道国家码归一化与 GeoIP 就绪
  检查共用、配置导入按四层协议校验端口冲突并把冲突/超范围端口隧道记入 `skipped`；v1
  `set_tunnel_acl` 先判隧道存在（不存在 404，非法国家码或缺库 422）；Web 端非法国家码文案补
  `allow_countries:` / `deny_countries:` 字段前缀。
- 文档同步：22 册实施记录、`02-protocol.md` / `03-server-design/02` / `04-client-design.md` /
  `01-architecture.md` / `14-command-channel.md`、部署文档（多会话 × 连接/探测上限提醒）、
  `performance-and-stability.md` 精简与 `next-steps.md` 状态更新。

### 修复

- 流量页菜单图标由 `pulse` 改为 `mdi-pulse`（漏 `mdi-` 前缀导致空位）；路由表单测改为按
  `budding-icons.json` 精确比对 `mdi` 全名。
- 多会话 e2e 客户端 `--config` 改用相对路径（Git Bash 下原生 exe 不识别绝对 POSIX 路径）。

### 兼容性

- wire：`Hello.slot`、`HelloAck.max_sessions` 为可选增量字段，不升 `PROTO_VER`（仍 3）；
  `HelloAck.max_sessions` 缺省 0 专表旧服务端，新端即使上限 1 也显式写 1；旧客户端不发 `slot`
  与今日一致，新客户端遇旧服务端只开槽位 0，不产生互踢风暴。无新增迁移 / 数据表。
- API / 配置：`/api/sessions` 增 `slot`、`/api/settings` 增顶层 `max_sessions`、设置白名单
  15→16、`frlc.toml` 增可选 `sessions`（均 additive）；默认配置下行为与 0.1.22 一致，多会话吞吐
  叠加需服务端 `data_plane = round_robin` + 客户端 `sessions > 1`。每条会话占一条接入连接，
  N 条/族会 N 倍消耗 `max_conns_per_ip`（默认 128 / compat 256）、`max_conns_global`
  （默认 4096 / compat 8192）与握手 `probe_rate_per_min`（默认 60），同 NAT 出多客户端或 N 较大
  时按需调高；`max_streams_per_client` / `max_udp_sessions_per_tunnel` / 隧道级 `max_conns`
  口径不变（客户端仍不执行 `max_streams`）。
- 本机归属隧道同主机名 DNS 结果缓存 30s（解析变更最多延迟 30s 生效，与客户端句柄缓存同时限）；
  UDP 单会话遇到超过当前接收上限的数据报时该包丢弃并把上限翻倍（与 UDP 允许丢包语义一致），
  后续大包正常转发、不产生截断载荷。
- 测试基线：Windows 574 passed / 6 ignored（frl 381、frl-proto 67、frl-service 14、
  frl-transport 49、frlc 63）；Linux 576 passed / 6 ignored（frl 382、frl-service 15，其余同；
  另有 6 ignored）。

## [0.1.22] - 2026-12-25

### 新增

- 管理面新增「流量」页（菜单位于「总览」之后）：1 小时 / 6 小时 / 24 小时 / 7 天 / 30 天 / 90 天 / 1 年
  范围预设 + 隧道筛选；`GET /api/stats/traffic` 响应追加 `axis`（`unit` / `divisor` / `max`，按窗口
  峰值选 B / KiB / MiB … PiB，空窗口为 B / 1 KiB）与每个点的 `bytes_in_scaled` / `bytes_out_scaled`；
  总览流量曲线同步改用自适应纵轴并新增「查看流量详情」入口。
- 管理面内嵌 Budding 运行时 1.9.11 → 1.9.16（`VENDOR_CACHE_KEY = "1.9.16"`）；`assets/ui-vendor/`
  改为平铺、只留当前一份（不再按版本号建目录，旧 `1.9.7/`、`1.9.8/`、`1.9.11/` 目录已删除），
  升级时原地覆盖 8 个上游文件并重算 `SHA256SUMS`。1.9.12–1.9.16 无 Schema 字段 / 动作 / 指令 /
  公共导出破坏性变化。

### 变更

- 后台维护任务统一（`maintenance.rs`）：原流量聚合 / 连接日志 / 滥用状态三个 600s 清理循环合并为
  单任务串行执行（首轮延迟 180s，之后每 600s 一轮），整轮删到行才做一次 `wal_checkpoint(TRUNCATE)`；
  常驻周期任务 9 → 7，日志文案、保留期默认值与 `frl stats purge` 入口不变。
- 全站取消管理面自动刷新（`autoRefresh`）：总览 / 安全策略 / 设置页头新增「刷新」；抽屉表格把
  `source` 下沉到表格节点，改用节点 `id` + `invoke reload` 手动刷新；顶栏只保留「退出」，不再显示
  当前用户。
- 管理面安全加固：内部错误（500）不再回显 SQLite / serde 等细节；前缀内全部响应统一加 CSP
  （脚本仅同源 + 每请求随机 nonce，样式允许内联）、`X-Content-Type-Options: nosniff`、
  `X-Frame-Options: DENY`、`Referrer-Policy: no-referrer`，TLS 下追加 HSTS，`/api/*` 与 `/v1/*`
  未显式声明缓存时默认 `Cache-Control: no-store`；改口令成功后保留当前会话、注销其余会话；
  登录失败审计用户名截断到 64 字符；用户名错误同样执行一次 Argon2 校验。
- 文档与代码注释一致性整理：同步保留期 / 手动刷新 / CSP / Budding 平铺 / 十一页 / 设置项 15 项等
  现状口径，补全 e2e 脚本清单，清理失效的审查章节引用；超限分册压缩回体积红线内。

### 兼容性

- 无新增迁移、无协议 / wire / CLI / 配置变更；`/api/stats/traffic` 仅追加 `axis` 与 `*_scaled`
  字段，旧字段语义不变；`/api/auth/password` 成功后其他已登录会话立即失效；管理面响应新增安全头
  （反向代理不要改写管理面 HTML，否则每请求 nonce 失效）；管理面运行时随二进制内置升级，无前端
  构建步骤。
  测试基线：543 passed / 6 ignored（Windows；frl 369、frl-proto 64、frl-service 14、
  frl-transport 46、frlc 50；Linux 侧计数以 CI 为准）。

## [0.1.21] - 2026-12-23

### 新增

- 管理面内嵌 Budding 运行时 1.9.7 → 1.9.11（`VENDOR_CACHE_KEY = "1.9.11"`，`1.9.8/` 留作历史对照）。
  1.9.8 新增 `tree-view` 数据组件；1.9.9 起默认请求非 2xx 抛结构化 `ApiError`（`message` 为服务端原文）、
  新增内置 `bytes` / `ago` 过滤器与 `ARRAY_MAP` / `WHERE` / `CONCAT_WS` / `OBJECT_ENTRIES` /
  `OBJECT_JOIN` / `SPLIT` 选项；1.9.10 起 `budding.css` 与相对 Pack 地址自动继承脚本 query 的 `?v=`；
  1.9.11 起 `theme` 支持 `preset: "light" | "dark"` 并按模式嵌套覆盖，移除旧组件 `loop` / `service`
  （本仓库未使用）。
- `GET /api/stats/traffic` 的 `points` 按 `step` 补零为稠密序列（每点含 `ts` 与 `ts_ms`），响应新增
  `totals`（`bytes_in` / `bytes_out` / `peak` / `empty`），首页流量曲线与脚注 / 空态读取该结果。

### 变更

- 管理面外壳由 276 行精简到 116 行：删除 `fmtBytes`、`ago`、`methodList`、`clientTunnels`、
  `tunnelHint`、`dropSummary`、`splitList`、`tunnelPolicyBrief`、`tunnelLimits` 等展示 helper 与
  `platform` / `requestWithMessage` 覆盖；主题改为 `preset: "dark"` + 扁平品牌令牌；不显式传 `css`
  与 Pack 版本。页面 Schema 改用内置 `bytes` / `ago` 过滤器与 `ARRAY_MAP` / `WHERE` / `CONCAT_WS` /
  `OBJECT_JOIN` / `SPLIT` 表达式（映射表放节点 `data`），表单删除静态 `errorMessage`；
  按 1.9.11 组件目录收紧 `switch` 的 `hint`、`persistentHint` 白名单与 `confirm` 的 `color`。

### 修复

- 接入点取消 `quic` 并重载监听后客户端仍无限重试「QUIC 建连失败」：`HelloAck.carriers` 统一回传
  端点勾选的全部方式（TCP 会话也含 `quic`），客户端收到后把「本地址无任何候选在名单内」的传输族
  立即停掉（空名单不裁剪）。帧与字段不变，但需双端同版本；旧接入码里的 `quic` 在重新发码前仍可能
  触发一次握手前竞态重试。

### 兼容性

- 无新增迁移、无 CLI / 配置变更；`HelloAck.carriers` 语义变更需服务端与客户端同版本（旧服务端 +
  新客户端会误停未启用的传输族）；`/api/stats/traffic` 仅追加 `totals` 并将 `points` 补零，
  连接日志等原有接口不变；管理面运行时随二进制内置升级，无前端构建步骤。
  测试基线：526 passed / 6 ignored（Windows；Linux 侧计数以 CI 为准）。

## [0.1.20] - 2026-12-22

### 新增

- 连接日志「隧道」「客户端」列改为 `名字 (#id)`：内置归属显示 `服务端自身 (#id)`，实体已删除时
  回退 `#id（已删除）`；两列均可按列头漏斗筛选，展示 / 筛选 / CSV 导出与隧道抽屉「最近连接」
  同一口径。`GET /api/logs/connections` 与 `/v1/logs/connections` 每行追加只读字段
  `tunnel_label` / `client_label`（原 `tunnel_id` / `client_id` 不变）。
- 管理面内嵌 Budding 运行时 1.9.6 → 1.9.7（图标子集 83 → 85 个字形；`VENDOR_CACHE_KEY = "1.9.7"`）。
  适配其破坏性变更：`props.items` 迁入节点数据域，列表类组件改用 `dataExp.items`，静态 / 远程
  候选项改用 `data.items` 或节点顶层 `source`，并新增遍历单测禁止旧写法回流。

### 变更

- 管理面外壳瘦身：退出登录、登录成功重载、数字千分位、完整时间、国家名单改用内核内置能力；
  删除无调用方的辅助函数与 `frl:logout` / `frl:reload` 自定义动作。
- 收回 1.9.6 遗留的内核缺口补丁：表格导出按钮由内核并入头部工具条（删除 `.bud-table-toolbar`
  收起样式、`frl:exportCsv` 与 `parts::export_button`）；剪贴板 HTTP 回退改用内核内置实现；
  仅保留 `platform.request` 的服务端错误文案适配。
- 接入点页的「重载监听」「换握手路径」并入表格工具栏，与「刷新」「新增接入点」同一行。

### 修复

- 首页「近 24 小时流量」曲线恒为 0：流量卡片改读对象响应的 `points`（此前 Schema 误用 `items`，
  对象响应不会写入 `items`，导致曲线 / 脚注 / 空态拿不到数据）。
- 同版本号下页面 Schema 改结构仍 304 复用旧缓存（连接日志列显示旧 id）：ETag 改为按实际下发的
  JSON 响应体取摘要（`sha256` 前 16 字节），内容不变仍可命中 304，结构改动必换 ETag。

### 兼容性

- 无新增迁移、无协议 / 配置 / CLI 契约变更；连接日志接口仅追加只读字段
  `tunnel_label` / `client_label`；管理面运行时随二进制内置升级，无前端构建步骤。
  测试基线：519 passed / 6 ignored（Windows；Linux 侧计数以 CI 为准）。

## [0.1.19] - 2026-12-20

### 变更

- 热路径运行时消耗优化（仅内部实现，不改变功能行为）：
  - 转发缓冲改为自适应：起始 4 KiB，连续读满倍增到 32 KiB；取消检查移出逐块读写路径；
    服务端 / 客户端的 `TcpStream` 侧改用 `into_split()` 拆半转发，去掉每连接 4 个锁。
  - yamux 单帧上限 `split_send_size` 16 KiB → 32 KiB；承载层写合并落地——`WsStream`
    内建待发缓冲（帧头内联、帧体整块交底层），TCP / TLS / httpupgrade 通过 `WriteCoalesce`
    以 `poll_write_vectored` 将帧头与帧体合并为一次写出；`WsStream` 读侧直接按偏移切片
    `Bytes`，去掉每消息整包拷贝。同机 A/B（单流 512 MiB，release）：raw TCP 吞吐
    +10%（Windows）/ +19.4%（Linux 固定 VM），WS +9.7% / +6.2%。
  - 每连接 / 每包开销：建连准入的 ACL 与国家名单合并为一次策略快照；`StreamHead` 流头
    改栈缓冲编码（`encode_into`），连接日志远端地址延后到写库时格式化；UDP 会话句柄合并为
    单 `Arc`，写侧按 ≤64 KiB 合并待发帧一次写出，客户端 UDP 下行同样排空已就绪回包合并写；
    `AbuseGuard` 无活跃封禁时走原子快路径，建流选路与会话表查询减少临时分配。
- 性能基准口径调整：`tests/perf/perf-ci.sh` 短连接 2000 → 6000 连接、UDP 5000 → 10000 包/会话，
  开跑前自动 `ulimit -n 65536`，支持 `BIN_DIR` / `OUT_DIR`；新增 `tests/perf/ab-bench.sh`
  同机 A/B 工具（两套 release 二进制交替运行，输出吞吐与单位 CPU 中位对比）。

### 兼容性

- 无新增迁移、无协议 / 配置 / REST / CLI 契约变更；转发行为与功能保持不变，仅内部热路径
  与性能测试脚本调整。测试基线：516 passed / 6 ignored（Windows；Linux 固定 VM 518，
  多 2 条 Unix 专属用例）。

## [0.1.18] - 2026-12-19

### 新增

- 发布配套：`docs/release-checklist.md`、`docs/linux-acceptance.md`；`frl` / `frlc` 的
  `--version` 输出带短 commit（`X.Y.Z (<短 commit>)`，`release.yml` 双端按前缀校验）。
- `frl schedule list|add|set|rm|run|pause|resume` CLI（与管理面同一份 store 校验，审计 actor=`cli`）。
- `tests/e2e/upgrade-e2e.sh`（旧 schema 库自动迁移、数据 / 接入码 / 隧道保留、未来版本库被拒）
  与 `tests/e2e/schedule-e2e.sh`（定时开关全链路），均纳入 `e2e.yml` 每日全量（11 个专项）。
- IPv6 双栈监听（F3）：隧道公网端口（TCP / UDP / 域名共享端口 / 分配探测）默认绑定 `[::]` 双栈，
  系统未启用 IPv6 时自动回退 `0.0.0.0`；接入点与管理面填 `[::]:port` 即为双栈监听；双栈入口的
  IPv4 对端（`::ffff:a.b.c.d`）统一归一成 v4，连接日志 / PROXY 地址块 / 每 IP 计数口径不变；
  客户端支持经 IPv6 服务器接入（含 QUIC）与 IPv4 / IPv6 内网目标（TCP / UDP）。
- `tests/e2e/ipv6-e2e.sh`（接入点 `[::]` 双栈 + 客户端经 `[::1]` 接入、同一隧道端口 `[::1]` 与
  `127.0.0.1` 双向校验、IPv6 内网目标 `::1` 转发），纳入 `e2e.yml` 每日全量（12 个专项）。

### 变更

- `tls.min_version` 随安全预设收紧：`strict` / `balanced` 仅 TLS 1.3，`compat` 允许 TLS 1.2；
  `GET /api/security` 新增只读字段 `tls_min_version`，切换预设热重建 TLS 接收器（仅影响新连接）。
- UDP 隧道收包循环与域名端口 accept 循环接入共用崩溃自愈（退避重建 + `frl_tunnel_restarts_total`，
  与 TCP accept 同一套监管）。

### 修复

- 定时调度 `fire_schedule` 改用 `BEGIN IMMEDIATE` 事务，避免与连接日志批量落盘等并发写
  撞上 `SQLITE_BUSY_SNAPSHOT` 导致到期动作最多推迟 30s 重试。
- 客户端 `ws` / `wss` / `httpupgrade` 握手对 IPv6 字面量主机补上方括号（`ws://[::1]/...`、
  `Host: [::1]`），修复经 IPv6 地址接入时客户端侧握手失败。
- 自建监听 socket 在 Unix 上恢复 `SO_REUSEADDR`（与 tokio 默认一致），修复重启 / 重载监听时
  旧连接尚在 `TIME_WAIT` 导致 `Address already in use` 无法重绑同一端口（Linux E2E 发现）。

### 兼容性

- 无新增迁移、无协议变更；`GET /api/security` 仅新增只读字段 `tls_min_version`；
  `--version` 文本新增短 commit 后缀（`release.yml` 已同步按前缀校验）。隧道公网端口与接入点
  默认改为 `[::]` 双栈监听（IPv4 仍可访问，系统无 IPv6 自动回退 `0.0.0.0`）。

## [0.1.17] - 2026-12-19

### 新增

- API 令牌第二阶段：scope 按实体拆为 8 个且严格独立（`health:read`、`metrics:read`、
  `tunnels:read|write`、`logs:read`、`audit:read`、`security:read|write`）；新增 `/v1` 运维接口：
  隧道列表/详情/来源名单、隧道启停、连接日志、审计日志、全局国家名单；仅 `GET` / `POST`，
  错误体统一 `{code, message}`，未定义 `/v1/*` 路径也先经 Bearer 鉴权。

### 变更

- 管理面七个列表页工具栏去掉统计摘要；隧道页「来源限制 / 定时」列的「修改」按钮改为铅笔图标 + tooltip。
- 入口前缀解析、随机令牌生成、承载伪装响应、令牌日长常量各合并为单一实现（无行为变化）。

### 兼容性

- 无新增迁移、无协议 / 客户端改动。
- 旧 `read` / `write` scope 不再识别；曾用旧 scope 创建的令牌需按新 scope 重建。

## [0.1.16] - 2026-12-18

### 新增

- 隧道列表「定时」列在全局暂停时显式显示「全局暂停」；`GET /api/tunnels` 新增只读字段 `schedule_paused`。

### 变更

- 管理面页头统一（去重复标题与静态提示，工具栏合并导出 CSV）；新建隧道弹窗去掉限速 / 并发上限
  （可在编辑抽屉调整）；编辑抽屉去掉启用开关；复制地址 / 接入码 / 令牌在 HTTP 内网环境可用（降级回退）；
  来源限制抽屉改为整行竖向排布，抽屉表单按钮统一移到图层页脚。
- 高频路径两把全局锁分片：`Registry` 流配额按 `client_id`、`ConnectionLimiter::per_ip` 按来源 IP 各分 16 片；
  全局建连名额改 CAS 原子占位并收紧并发越界。

### 兼容性

- 无破坏性变更、无新增迁移、无协议改动；仅新增 `schedule_paused` 字段。

## [0.1.15] - 2026-12-17

### 新增

- API 令牌第一阶段：对外接口命名空间 `<入口前缀>/v1/*`（`/v1/healthz`、`/v1/readyz`、`/v1/metrics`），
  只接受 `Authorization: Bearer frl_api_...`，与 Web 会话（Cookie + CSRF）完全隔离；管理面「API 令牌」页、
  `/api/api-tokens*` 与 `frl api-token create|list|revoke`；令牌库中只存 SHA-256；迁移 `0006_api_tokens.sql`。
- `e2e.yml` 新增 Windows 最小集（`tcp-e2e.sh` + `access-point-e2e.sh`）。

### 变更 / 破坏性变更

- 旧免鉴权端点 `<前缀>/healthz|readyz|metrics` 移除（404），探针 / 监控需改用 `/v1/*` 并携带 Bearer 令牌。
- 经典单文件管理页移除：`[admin] ui = "classic"` 不再接受（仅接受 `sdui`），`/legacy`、`/sdui` 入口移除。
- 补齐升级 / 回滚 runbook、Windows 部署与迁移冻结说明；精简超限设计分册。

## [0.1.14] - 2026-12-17

### 变更

- 管理面同步 Budding 1.9.6（图层 `persistent`、资源引用带版本号）与同版本热修（百分比宽度恢复）；
  适配图层壳的抽屉宽度（`vw`）与确认框用例定位。

## [0.1.13] - 2026-12-16

### 新增

- 性能回归基线 CI（`.github/workflows/perf.yml`）：TCP 大流 / TCP 短连接 / UDP 回显三场景，
  可选多客户端扩展性场景（`SCALE_CLIENTS`）。

### 变更

- 服务模式通过 tracing 记录线程 panic；暂时关闭 macOS 构建与测试（托管 runner 排队耗时）。
- 管理面定时规则新建表单与表格对齐修复。

## [0.1.12] - 2026-12-16

### 变更

- 同步 Budding 1.9.5 重建版（`flex` 新增 `noMargin`）；定时规则新增表单改用 `props.initialValues`。

## [0.1.11] - 2026-12-16

### 新增

- 域名隧道（ADR-019）：一条隧道绑定一个域名，HTTPS 按 SNI、HTTP 按 Host 命中转发，未命中直接断开；
  复用 `kind='sni'` + 新增 `protocol`（`tls` / `http` / `both`）；迁移 `0005_tunnel_protocol.sql`。
- 管理面 UI 第七 / 八轮（隧道页列内修改入口、客户端页列内入口、设置页竖向标签）。

### 修复

- 停用 / 删除隧道时强制关闭在途连接；修复 e2e 会话延迟解析。

## [0.1.10] - 2026-12-15

### 修复

- 令牌轮换宽限期 `grace_ms = 0` 时不再接受轮换前旧哈希（毫秒级竞态）。

## [0.1.9] - 2026-12-15

### 修复

- 管理面国家 / IP 名单初值回显修正；列表页去掉外层 card。

## [0.1.8] - 2026-12-15

### 变更

- 管理面 UI 第四轮：表头筛选、工具栏整理、单国家输入。

## [0.1.7] - 2026-12-14

### 变更

- 管理面 UI 交互对齐轮二：深色主题、外壳、表格可读性、表单说明、配置快照差异与回滚。

## [0.1.6] - 2026-12-14

### 新增

- 隧道定时开关（cron）：迁移 `0004_tunnel_schedules.sql`、调度器与 SDUI 入口。
- 被闸门拒绝的连接入表（来源 ACL / 国家名单）：迁移 `0003_denied_conn_logs.sql`。
- 管理面改为 Schema 驱动 SDUI，并完成体验对齐（新建弹窗、接入码确认、补齐旧版能力）。

## [0.1.5] - 2026-12-14

### 新增

- 客户端二进制改名 `frl-client` → `frlc`，支持 `frlc.toml` 配置化（ADR-017）。
- 服务注册与管理内置到二进制（Windows SCM / Linux systemd）；Linux 发行包拆为 gnu 与 musl 两份。
- 会话 RTT 展示与客户端 CLI 完善；E2E 脚本补齐。

## [0.1.4] - 2026-12-12

### 变更

- 管理面自签 TLS / 随机入口路径与发布工作流完善（详见 `docs/changes/2026-12-12.md`）。

## [0.1.3] - 2026-12-12

### 变更

- 客户端 CLI、目标白名单校验与管理面接口修订（详见 `docs/changes/2026-12-12.md`）。

## [0.1.2] - 2026-12-12

### 变更

- 客户端监督器重构（地址故障转移与重连退避）；目标健康改为客户端被动判定（协议 v3）；
  管理面 `[admin] path` 默认 `auto` 随机入口前缀。

## [0.1.1] - 2026-12-11

### 变更

- 统计口径修正、存储边界治理与流量三层聚合（分钟 / 小时 / 日）。

## [0.1.0] - 2026-12-11

首个对外发布版本：TCP / UDP 端口映射、六种接入方式、接入码与地址故障转移、管理面、
安全策略 / ACL / 限速 / Geo 国家名单、配置快照回滚、备份恢复与服务注册；M0–M9 已通过验收。
