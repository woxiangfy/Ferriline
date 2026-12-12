# 变更日志

格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [0.1.0] - 2026-12-11

首个对外发布版本：TCP / UDP 端口映射、六种承载、管理面与安全策略闭环；
M8 高并发停滞、SNI 分流、隧道 ACL / 限速 / 健康检查、配置快照回滚等均已在发布前完成验收。

### 新增

- **接入面按传输族建模（ADR-014 / ADR-015 / ADR-016）**：接入点 = 一个 `ip:port` + 方式勾选列表，
  同一端口可同时开 TCP 与 UDP（方式自带传输族）；删除 `carriers` 表（迁移 0010），方式改为挂在
  接入点上。握手路径升为**服务器级**设置 `settings.bridge_path`（迁移 0011 删除端点 `path` 列），
  所有接入点共用 `/ws/<hex>`，`frl endpoint rotate-path` 应急轮换全局路径。
- **接入码 v3 与地址故障转移**：接入码收敛为扁平的 `{v,t,p,m,pin,name?}`，**不含地址**；
  客户端用 `--server host:port[,port]` 给出有序候选，同一时刻只使用一个地址，只有当前地址
  故障或不稳定时才切下一个，切走后不主动切回（8s 无会话 / 全部承载被拒 / 连续 3 次失败 /
  60s 内断开 3 次触发；鉴权失败与协议不兼容长退避、不切换）。同一地址内 TCP / UDP 两族并行。
- **SNI 分流隧道**：`kind=sni` 的隧道按 ClientHello 的 `server_name` 分流，同一 443 可挂多条
  隧道；只读不终结 TLS，证书与密钥始终留在客户端。主机名大小写归一、非法写法建隧道即报错。
- **隧道级来源 ACL、限速与健康检查**：`allow_cidrs` / `deny_cidrs`（deny 优先）、
  `rate_kbps` 每方向限速；目标健康由客户端按真实数据连接的成败被动判定，随 `StatsSync`
  上报（`TunnelStats.health`），服务端不自建探测流；SNI 与 UDP 路径同样执行接入决策。
- **隧道级 PROXY protocol 注入**：隧道可配 `proxy_proto=none|v1|v2`（默认 none，仅 tcp/sni），
  客户端连上内网目标前先写一段标准 PROXY 头，内网 nginx / HAProxy 开启 `proxy_protocol`
  后即可在日志里看到公网访客真实 IP；流头随之升到 6 字节并携带源/目的地址，
  `PROTO_VER=3` 且不保留旧版本窗口（v3 删除探测流并新增 `TunnelStats.health`），**服务端与客户端必须同版本**；同一内网目标禁止混用模式。
- **数据面国家黑白名单（Geo，per-tunnel）**：`allow_countries` / `deny_countries`
  （ISO 3166-1 alpha-2，deny 优先，空 allow 不限），TCP / SNI / UDP 共用同一判定入口；
  库用本地 DB-IP Lite CSV（`data_dir/geoip/country-v4.csv(.gz)`、`country-v6.csv(.gz)`，不联网；
  支持 gzip 存储，解压用纯 Rust flate2，不链系统 zlib），
  按文件变化 60s 内热重载；已配置国家名单但库缺失/损坏时拒绝启动，库不可用时拒绝写入（`422`）。
  `frl geoip status|reload`；国家名单在建隧道时由管理面写入（CLI 已无 `tunnel add`）；
  指标 `frl_geo_db_ok` / `frl_geo_db_age_seconds` / `frl_geo_db_rows` / `frl_geo_denied_total`。
  **客户端接入面不做 Geo**（只限制公网访客访问隧道端口）。
- **数据库快照 CLI**：`frl db backup|restore|check`（`VACUUM INTO` 一致性快照、恢复前必须停服、
  完整性检查 + schema 版本校验）。
- **协议兼容窗口与兜底计数器**：`frl_proto_reject_total` / `frl_proto_legacy_total`、
  `frl_sni_unmatched_total`、`frl_relay_stalled_total`、`frl_admin_miss_total` 进 `/metrics`。
- **管理面 Web 页面重做**：左侧导航 + 哈希路由（刷新保持、可后退）、统一加载/空状态、
  抽屉与确认弹窗、窄屏表格卡片化（9 页在 390px 宽下无横向溢出）。总览 5s 自动刷新并补
  「最近操作」；客户端与隧道支持搜索/筛选/排序，**单客户端策略由 JSON `prompt` 改为表单**；
  隧道页可查看与编辑来源 ACL、限速与 SNI；安全策略按四组重排，设置页显示运行期生效值；
  日志与审计支持筛选、分页与 CSV 导出。
- **管理面交互重做**：客户端 / 隧道 / 接入点的「新建」改为工具栏按钮 + 弹窗（校验失败留在弹窗内、
  创建后就地展示一次性接入码）；安全策略页改为预设卡片 + 「继承 / 覆盖」徽标，切换预设前逐条列出
  「哪些继承值会变、哪些被覆盖值固定」，并支持逐项或整体「恢复基线」（`PATCH /api/security` 新增
  可选 `reset`，`GET` 新增 `presets` / `overrides`）；设置页改为侧栏锚点 + 分组卡片；
  未保存的改动统一显示在顶栏（不遮挡正在编辑的行）。
- **首页流量图补零**：采样器只为「有流量的分钟」落库，原始序列天然稀疏甚至为空。管理面改为按查询区间
  补零后绘图，补上时间轴 / 纵轴刻度与峰值时间；没有流量时明确显示「近 24 小时没有流量」，
  不再把空闲误报成「聚合数据还在积累」。
- **回滚差异预览**：`GET /api/config/current` 返回与快照同构的当前配置，管理面可逐项列出
  「将新增 / 将删除 / 将修改 / 设置项 / 接入点」变化；回滚确认框列出会被删除的隧道名与目标。
  该接口（及快照详情）不再下发 `admin_password_hash`、`config_revision` 与客户端 `token_hash`。
- **配置快照与回滚**：每次配置变更（隧道、客户端、策略、设置、接入点）都在同一事务里落一份
  完整快照，保留 50 份 / 90 天；`GET /api/config/snapshots`、
  `GET /api/config/snapshots/{revision}`、`POST /api/config/rollback`，管理面新增「配置快照」页。
  回滚是精确恢复（快照后新增的隧道与设置项会被删除），但管理员口令与版本号永不回滚——
  回滚不该把管理员锁在门外。内容没变的重复对齐不会产生快照，避免重启几次就把保留额度刷满。
- **管理面可选自签 TLS**：`[admin] tls = true` 后只监听 HTTPS（不再监听明文），自签证书落在
  `data_dir/admin_tls/`（与数据面证书分开），启动日志打印 SHA-256 指纹；外部证书用
  `tls_cert` / `tls_key`。会话 Cookie 在 TLS 下加 `Secure`；HSTS 不开启（自签会锁死警告页）。
- **管理面随机入口路径**：`[admin] path = "auto"` 首启生成 22 字符随机前缀并落
  `data_dir/admin.path`（0600），**全部**路由都在前缀下（含 `/healthz`、`/readyz`、`/metrics`），
  前缀之外一律 404 且响应体一致；`frl admin path [--reset] [--hint docker|k8s|prometheus]`
  取回/重置前缀并打印探针配置片段。`/metrics` 新增 `frl_admin_miss_total`（扫描信号）。
- `frl_transport::relay`：双向转发原语，语义同 `copy_bidirectional`，另保证「一侧半关闭后
  另一侧静默超过 60s 就强制收尾」，并把方向字节数交回调用方。
- 零配置客户端：单条 `frl1://` 接入码 + `--server` 地址，承载、隧道、策略全部由服务端下发。
- 六种承载：`wss`、`httpupgrade`、`quic`（接入码默认声明）+ `tls`、`tcp`、`ws`（仅调试）。
- TCP 端口映射：单会话多流、半关闭透传、字节统计与连接日志。
- UDP 端口映射：按源地址建会话、`[u16 len]` 分帧、空闲回收与容量上限。
- 管理面：内嵌单页 UI（零构建）、REST、CSRF、Argon2id 口令、登录限流。
- 安全策略：三档预设、三层合并、IP 白名单、`target_allowlist`、fail2ban、伪装响应、两道有效期。
- 可观测性：Prometheus 指标、`/healthz`、`/readyz`、连接日志批量落盘与保留期清理。
- 交付：`frl service install`（Windows SCM / Linux systemd 内置注册）、systemd unit 模板、Dockerfile、NSSM 兜底脚本。
- 数据库每日 `VACUUM INTO` 备份（保留 7 份）与启动完整性检查。

### 变更

- 管理面请求体上限显式设为 1 MiB（此前取 axum 默认 2 MiB）。
- 明文承载启用即告警（此前只在 `strict` 预设下告警）。
- HTTP 握手头改为整体 10s 超时（此前逐字节超时，慢速连接可长时间占用）。
- 新建接入点默认只勾选接入码会声明的方式（`wss` / `httpupgrade` / `quic`）；`tls` 与明文方式
  需要显式勾选，且只能通过调试模式（裸 token + `--pin` / `--path`）接入。
- 配置快照导出格式升到 v4：端点不再携带 `path`，路径随 `settings.bridge_path` 一起回滚。

### 修复

- **SNI 隧道变更不记快照、不广播配置**：`reconcile()` 的变更标记只覆盖独立 listener，
  SNI 走 `reconcile_sni()` 且不设标记，于是新建/删除/改端口的 SNI 隧道不会递增
  `config_revision`、不落快照，也不会推给在线客户端（客户端要重连才知道新隧道）。
  `reconcile_sni` 现在返回结构变化标记并合入广播条件。
- **首页「聚合数据还在积累」永远不消失**：采样器只在某分钟有流量时写桶，前端却把「点数 < 2」当成
  「还在采样」，于是空闲实例运行再久也一直是空态。改为补零绘制 + 如实区分「没有流量」。
- **设置页会把「未设置」当空值提交**：管理面原来把未显式设置过的项渲染成空输入框，整表保存时
  会把空串写入（`public_host` 被静默清空，数字项触发 422）。现在只提交用户改动过的字段。
- **`frl config export` 漏导隧道配置**：导出条目没有 `sni_host` / `allow_cidrs` / `deny_cidrs` /
  `rate_kbps`，用它做备份恢复会把 SNI 分流与 ACL 静默抹掉。导出格式已升版并兼容旧文件。
- 高并发重复压测后，个别连接会停在「一侧已半关闭、另一侧等不到 EOF」的状态，
  `active_streams` 不归零、用户要等到心跳超时才断开。转发已改用 `relay`：
  60s 静默即收尾并打 `warn`，合法长响应（仍有字节流动）不受影响。
- **SNI 隧道绕过接入决策**：`allow_cidrs`、accept 限速、目标 down 秒拒在 SNI 分流路径上
  全部不生效（`sni::handle` 直接进转发）。接入决策已抽成 `admit()`，普通 TCP 与 SNI 共用。
  升级后此前「配了但不生效」的 SNI ACL 会开始真的拦截来源。
- **UDP 隧道不执行来源 ACL**：`UdpCtx` 里没有策略字段，CLI/API 配了等于没配。改为逐包判定
  （UDP 源可伪造，按包比按会话可靠）。
- UDP 隧道的 `rate_kbps` 此前可设但无效，现在建隧道与 PATCH 都明确拒绝（422），不再静默。
- UDP 隧道曾因 TCP 探测被误判为 `down`：v3 起删除探测流，健康只由真实连接驱动，UDP 自然保持 `unknown`。
- SNI 分流只 `peek` 一次即解析：ClientHello 跨 TCP 段时（如后量子混合密钥交换）被误判为
  「无 SNI」并断开，表现为偶发握手失败。现按记录头长度续读，仍受 3s / 4 KiB 上限约束。
- `sni_host` 未归一化大小写：`A.example.com` 与 `a.example.com` 能同时建成功，路由表互相覆盖，
  其中一条永不命中。现在写入转小写、冲突判定不区分大小写。
- `sni_host` 校验过松：`*.example.com`、`a.example.com:443` 这类永不匹配的写法现在建隧道即报错。
- 管理面无法创建 SNI 隧道（用线格式类型校验隧道类型，`sni` 被判非法），现在 `POST /api/tunnels`
  与 `allowed_kinds` 都按正确的集合判定。
- 来源规则解析失败时策略退化为「放行所有人」（fail-open），现在退化为「拒绝所有来源」并打 error 日志。
- 半关闭静默兜底收尾时未显式半关闭，内核缓冲仍有未读数据时对端拿到 RST 而非 EOF，已补 `shutdown()`。
- 隧道更新与设置项修改改为「先校验、后单次写入 / 单事务」，不再出现「报 409 但字段已改」
  或「非法端口区间留在库里」的半更新。
- UDP 会话表不再持锁跨 `await`，单个会话建流慢不会阻塞整条隧道的收包与回收。
- 改隧道 `public_port` 与自动分配共用同一把锁，消除窄窗口端口竞态。
- UDP 分帧解码补上上限校验，与编码口径一致。
- IP / 目标白名单先解析全部规则再匹配，非法规则不再因前一条命中而被静默跳过。
- ws 伪装响应不再回显中文诊断文本。
- 删除建库后从未使用的 `sessions` 表（新增迁移 `0005`）。

### 已知限制

- `bridge_path` 轮换只影响 TCP 接入面；QUIC 不携带 HTTP 路径。怀疑接入码泄露时应同时轮换 token。
- 只有 `tls` / 明文方式的接入点不再能生成接入码，需要至少启用 `wss` / `httpupgrade` / `quic` 之一。
