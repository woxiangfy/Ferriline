# 性能与稳定性基线

> 性能与稳定性专项：运行模型、性能回归 CI、暂缓项、优化项清单与已处理记录摘要。
> 原 `docs/next-steps.md` 的 S7（fuzz）/ S8（24h 长稳）/ S9（性能回归基线）/ S11（端到端容量基线）并入本文；
> 已完成项的完整过程在 `docs/changes/`（2026-12-18 / 2026-12-20 / 2026-12-26），本文只留结论与入口。

## 1. 运行模型与已知开销

**模式：单进程、多线程。** 服务端 `frl` 与客户端 `frlc` 都是单进程，入口用
`tokio::runtime::Runtime::new()`（默认多线程调度器，工作线程数 = 逻辑 CPU 核数），无多进程、
无 `SO_REUSEPORT` 分片。进程内：

- 每条接入会话由一个 yamux driver 任务独占推进（收帧、窗口、ping 与底层 TLS 读写）；
- 每条公网连接 spawn 一个任务，转发由两条泵（`try_join!`）并发搬运双向数据；
- SQLite、日志等慢操作走阻塞线程池或后台任务，不进入转发热路径。

**已知开销与不足（按影响排序）：**

| 项 | 现状 | 影响 |
| --- | --- | --- |
| 用户态拷贝 | 字节路径 `socket → relay 自适应 4–32 KiB 缓冲 → yamux 帧 → TLS 加密 → socket`，Linux `splice` 未使用 | 大流量 CPU 成本高于内核转发 |
| 单会话串行 | 同一客户端的多条流共享一条会话的 driver 任务与 TLS 状态 | 单客户端吞吐受单核限制，多客户端才能占满多核 |
| 锁竞争（2026-12-18 已缓解） | `Registry::streams`（每客户端在途流计数）与 `ConnectionLimiter::per_ip`（每 IP 接入连接数）各分 16 片（按 `client_id` / 来源 IP），建连准入的全局名额改 CAS 原子占位 | 跨客户端/跨来源竞争已拆开；同一客户端（或同一 IP）仍落同一分片串行 |
| 每连接固定成本 | 每流两条泵各 4 KiB 起始缓冲（连续读满倍增到 32 KiB）+ 任务/future；万级并发线性增长 | 内存与调度开销 |
| UDP 逐包处理 | 每包查表、判 ACL/Geo、过有界队列；无 `recvmmsg/sendmmsg` 批处理（回包缓冲 2026-12-26 起按需增长，起始 2 KiB） | 高 PPS 时系统调用与锁开销偏高 |
| SQLite 单写者 | 连接日志、流量聚合、审计日志共用一个库；日志已做有界队列（满即丢并计数）与批量提交 | 不会阻塞转发，但高连接速率下会丢日志、存在写放大 |
| Windows 自唤醒 | 为兜底半关闭问题，长静默连接按 2s→30s 重 poll（仅 Windows 编译） | 空闲连接多时有少量定时器开销 |

## 2. 性能回归 CI（原 S9）

- **工作流**：`.github/workflows/perf.yml`，每周一北京时间 02:30（UTC 周日 18:30）定时跑，
  也可 `workflow_dispatch` 手动触发；设置 `SCALE_CLIENTS="2 4"` 追加多客户端扩展性场景（本地不设则跳过）。
- **脚本**：`tests/perf/perf-ci.sh`。**release 构建**、**wss 承载**、**单客户端**，经管理面建 TCP + UDP
  两条隧道；开跑前按 `stress-test-m8.txt` 同口径临时放开保护性默认值（`accept_rate_per_tunnel=0`、
  `max_streams_per_client=65535`、`max_conns_per_ip/global=65535`，否则默认 200 次/秒 accept 限速会把
  突发短连接按设计丢弃），固定参数跑 3 轮取中位：

  | 场景 | 固定参数 | 指标 |
  | --- | --- | --- |
  | TCP 大流 | 128 MiB × 8 连接 × 3 轮 | 平均吞吐（MiB/s）、耗时、CPU 秒（服务端/客户端）、字节校验一致 |
  | TCP 短连接 | 1 KiB × 6000 连接 × 3 轮 | 同上 |
  | UDP 回显 | 512 B × 10000 包 × 4 会话 × 3 轮 | 包/秒（pps）、耗时、CPU 秒、零丢包 |
  | 多客户端扩展性（可选，`SCALE_CLIENTS`） | 2 / 4 个独立客户端，每客户端 TCP 大流 128 MiB × 8 连接 × 3 轮 | 合计吞吐、相对单客户端倍数、耗时、服务端 CPU、客户端合计 CPU、各自字节校验一致 |

- **记录**：每轮结果写 `tests/perf/out/summary.md`（workflow 追加到 Job Summary），明细写
  `tests/perf/out/result.json`（commit、runner、内核、CPU 数、吞吐/耗时/CPU/RSS 样本），整个目录作为
  artifact `perf-<run_id>` 上传保留 90 天（含失败日志）。不做阈值门禁，只作冒烟与趋势参考（见 §2.1）。
- **本地运行**：`cargo build --release --all && bash tests/perf/perf-ci.sh`；`SCALE_CLIENTS="2 4"` 同时跑
  扩展性。端口 `18124/18180/10112/10113/19112/19113`（扩展性隧道 `10120–10123`），可用 `PORT_*` 与
  `PORT_SCALE_BASE` 覆盖。脚本顶部自动 `ulimit -n 65536`（短连接 6000 需要每进程上万 fd）；短连接并发
  不能再拉——回环临时端口约 2.8 万，3 轮累计建连超过它会因 TIME_WAIT 耗尽越跑越慢（20000×3 实测
  1.6s → 3.9s → 5.0s），6000×3 = 1.8 万留足余量。
- **同机 A/B**：`tests/perf/ab-bench.sh <A_BIN_DIR> [B_BIN_DIR]`——两套 release 二进制目录交替各整跑一次
  `perf-ci.sh`（默认 3 组，奇偶轮换先后顺序），汇总吞吐与单位 CPU（大流 ms/MiB、短连接 ms/连接、
  UDP µs/往返）的 A/B 中位对比到 `tests/perf/out/ab-<UTC 时间戳>/summary.md`；`BIN_DIR` / `OUT_DIR` 就是
  为它准备的。共享 runner 不用于归因，A/B 只在同一台机器上跑。
- **口径变更**：任何场景参数、轮数、承载或构建类型改动，必须同步修改本节与 `perf-ci.sh`。

### 2.1 基线口径（2026-12-20 起）

- 共享 runner 同一二进制复跑波动可达 ±30% 以上，无法归因到具体优化：**托管 runner 跑分不作基线**，
  2026-12-16 至 2026-12-20 的旧跑分表与流水号已删除（需要时见 git 历史与 `docs/changes/`；旧记录里的
  「§2.1 / §2.2」即指这些已删数据）。`perf.yml` 只保留作构建/脚本冒烟与趋势参考，不设阈值门禁。
- 性能验收用**同机 A/B**（Windows 本机 / 固定 Linux VM），同时看吞吐与单位 CPU。
- 多客户端扩展性在 4 vCPU 共享 runner 上无法区分单会话上限（服务端、客户端与压测进程同机争抢），
  待 §3.1 容量基线在独立环境再验。

## 3. 暂缓项（需要专用机或夜间窗口，继续暂缓，不阻塞发布）

### 3.1 端到端容量基线（原 S11）

- **待补内容**：在「隧道 × 客户端 × 连接」维度测 100 客户端 × 5 隧道 × 20 并发，
  记录 fd、内存、CPU、SQLite 写入放大与 WAL 增长，结论写入 `docs/stress-test-*.txt` 并回填本文。
- **为什么暂缓**：完整规模需要专用机（避免压测进程与开发机 / 被测进程同机争抢）与整块测试时间，
  2026-12-16 明确暂缓。固定 Linux VM（4 vCPU / 3.8 GiB）只够在恢复时先做缩比阶梯预检
  （如 20×5×20 或 100×1×20，看 RSS / fd / WAL 线性度），不跑完整 100×5×20。
- **采样项（恢复时照此做）**：服务端/客户端 RSS、进程 fd 数、tokio 任务数、`active_streams`
  归零、`frl_connlog_dropped_total`、`frl.db-wal` 大小、每客户端吞吐。

### 3.2 24h 长稳 soak（原 S8）

- **待补内容**：夜间 8h/24h soak，持续短连接与长连接的混合负载，采 `RSS / fd / 任务数 /
  active_streams / WAL 大小` 时间曲线，结束断言 `active_streams = 0` 且各项无单调增长。
- **为什么暂缓**：要夜间真跑一轮才有结论，当前没有整夜窗口；恢复后先做 8h，再扩到 24h。
- **现状基线**：只有分钟级压测（1200 并发 × 8 轮，见 `docs/stress-test-m8.txt`），只暴露短时问题，
  泄漏类问题需小时级。

### 3.3 协议层 fuzz（原 S7）

- **待补内容**：`cargo-fuzz` 三个 target（`frame` / `stream_head` / `udp_len`）+ 语料库，夜间跑 10 分钟。
- **为什么暂缓**：需要 nightly 工具链与安装 `cargo-fuzz`（按协作约定先批准再装）及语料库积累，
  可作为独立 PR 提交；三个解码器已有短头 / 未知类型 / 超限长度单测，不阻塞发布。

## 4. 优化项清单

### 4.1 已处理记录（摘要；过程与单测明细见 `docs/changes/`）

- **2026-12-18 热点全局锁拆分**：`Registry::streams` 按 `client_id`、`ConnectionLimiter::per_ip` 按来源 IP
  各分 16 片；建连准入全局名额改 CAS 原子占位（顺带收紧原先可短暂越界的上限）。语义与接口不变，
  锁竞争微基准（4 线程）约 3 倍，见 `docs/changes/2026-12-18.md`。
- **2026-12-20 运行时消耗排查**（`docs/changes/2026-12-20.md`）：
  - 逐字节：`relay` 取消分支从每块读/写 `select!` 移到外层；转发缓冲改为自适应（起始 4 KiB，连续读满
    2 次翻倍，上限 32 KiB）；yamux `split_send_size` 16 → 32 KiB；服务端与客户端 `TcpStream` 侧改
    `into_split()`（去掉每连接 4 个 `Arc<Mutex<T>>` 与每块读写加锁）；`StreamHead::encode_into` 写栈缓冲、
    `ConnLogEntry.remote` 存 `SocketAddr`、准入 ACL/国家共用一份快照，降低每连接固定分配。
  - 每连接固定分配与准入：`pick_session_and_acquire` 不再分配候选 `Vec`；`local_addr()` 仅 PROXY 非 `none`
    时调用；客户端隧道表条目存 `Arc<TunnelEntry>`；`AbuseGuard::is_blocked` 加 `AtomicBool` 快路径。
  - UDP：会话热路径句柄收进单个 `Arc<SessionInner>`（每包 5 次引用计数克隆 → 1 次）；写任务 `try_recv`
    排空已就绪包并按 ≤64 KiB 合并成一段 `[len][payload]` 一次写出（流上格式不变、不增加等待延迟）。
  - 承载层写合并：`ws.rs` 的 `WsStream` 内建待发缓冲（≤12B 帧头内联零分配，`flush`/`shutdown`/满
    `MAX_FRAME` 时 `mem::take` → `Bytes` 交 tungstenite，每帧 payload 拷贝 3 → 2 次）；新增
    `write_coalesce.rs`，`tcp` / `tls` / `httpupgrade` 走「≤12B 暂存 + `poll_write_vectored` 头/体一次提交」，
    帧体零用户态拷贝（不支持 vectored 的 `WsStream` 全透传）。
  - 同机 A/B（临时 transport 基准：yamux 单流 512 MiB × 3 轮/次，baseline 与新代码各 4 次交替，release，
    环回微基准，只作同机对比不作 CI 基线）：

    | 环境 | raw TCP（均值 / 中位，MiB/s） | WS（均值 / 中位，MiB/s） |
    | --- | --- | --- |
    | Windows 11（4 逻辑核） | 1244 → 1387（+10%）/ 1265 → 1396 | 977 → 1052（+9.7%）/ 975 → 1070 |
    | Debian 13 固定 VM（4 vCPU） | 1312.3 → 1566.4（+19.4%）/ 1300.0 → 1521.1（+17.0%） | 1149.2 → 1220.0（+6.2%）/ 1159.8 → 1225.4（+5.7%） |

    VM 波动较大（new tcp 单轮 1226–2025），方向一致、仅作同机结论。写合并为真聚合写已由 Windows
    `WSASend` 多 `WSABUF` 与 Linux VM `LD_PRELOAD` 钩 `writev(fd, iovcnt=2)` 实证。
  - 端到端 A/B（`tests/perf/ab-bench.sh`，固定 VM，release + wss + 单客户端，3 组交替）：TCP 短连接
    14.0 → 14.8 MiB/s（+5.7%）、单位 CPU 0.1233 → 0.1217 ms/连接（−1.3%，在噪声内）；TCP 大流
    659.5 → 657.7 MiB/s（−0.3%）、UDP 回显 12346 → 12270 pps（−0.6%）——收益小于测量分辨率，
    **短连接固定开销剩余占比已小，性能专项至此收手，转 0.2.0 F1**。
  - 决策：UDP 侧停止加码（不补 `udp-bench` 流水线/突发场景，`try_recv` 写合并是否在现场景生效不再
    单独验证；每包剩余 `now_ms()` / `last_active` / `cached_verdict` 占比小不单独优化）；短连接并发
    6000、UDP 每会话 10000 包为现行口径，不再上调。
- **2026-12-26 性能遗留收口**（`docs/changes/2026-12-26.md`）：
  - **本机归属隧道 DNS 缓存**：新增服务端共享 `ResolveCache`（`tunnel/resolve.rs`，TTL 30s、上限 256 条、
    失败不缓存，与客户端 `DnsCache` 同口径），挂 `Supervisor` / `TunnelShared` 由全部本机隧道共享；
    `local.rs` 的 TCP / UDP 拨号先查缓存，TCP 保持「解析 + 多地址按序拨号共用单个 `CONNECT_TIMEOUT`
    deadline」与健康证据口径。IP 字面量目标仍走 tokio 快速路径，收益只覆盖域名目标。
  - **UDP 回包缓冲按需增长**：新增 `frl_transport::udp_buf::DatagramRecvBuf`（`cap + 1` 边界识别：
    `len <= cap` 完整、`len == cap + 1` 丢弃该包并把上限翻倍，上限 65,507 后不再截断；初始 2 KiB），
    替换客户端下行与服务端本机会话的 65 KiB 预置回包缓冲；成帧缓冲由预置 64 KiB 改为按需增长。
    小包会话每会话常驻内存约 65 KiB → 约 2 KiB（8192 会话上界约 512 MiB → 约 16 MiB）；触发扩容的
    边界包丢弃并打 debug 日志，不静默转发截断载荷。
- **2026-12-26 客户端多会话（`docs/changes/2026-12-26.md`）**：客户端 `[[server]].sessions`
  （默认 1、1..=16）同服务器同传输族并行开 N 条会话；服务端设置项 `max_sessions_per_client`
  （默认 `min(CPU 核数, 8)`、1..=16）经 `HelloAck.max_sessions` 通告，`data_plane = round_robin`
  时新流在槽位间轮转。单客户端吞吐从「一条会话单核」抬到「多条会话多核」，不改转发路径、
  不新增迁移、不改流/连接配额口径；默认 `primary_backup` 下多会话只是热备（只取最早会话），
  叠加吞吐需服务端 `round_robin` + 客户端 `sessions > 1`。方案与边界见
  `docs/implementation-plan/22-client-multi-session.md`；本地未跑同机 A/B，收益实测留待 Linux VM。
- **2026-12-27 解码器确定性随机覆盖（`docs/changes/2026-12-27.md`）**：`crates/proto` 测试新增
  固定种子 SplitMix64 随机覆盖与 `decode_udp_len` 全量穷举（`FrameHeader::decode` /
  `StreamHead::decode` / `decode_udp_len`），+3 个用例（frl-proto 67 → 70，总量
  574 → 577 passed / 6 ignored），总耗时 < 10ms。价值是锁定解码契约与防回归，不替代 §3.3 的
  `cargo-fuzz`。
- **2026-12-27 连接日志丢失加固（`docs/changes/2026-12-27.md`，23 册）**：`denied / failed / ok` 三通道有界队列
  （4096 / 2048 / 8192）各自头丢保留最新；全路径丢弃计数 3×3（保留 `frl_connlog_dropped_total`，新增
  `frl_connlog_dropped_reason_total{class,reason}`）；批写失败只丢单通道单批，关停按 200 条逐通道分块
  （修整队单条 INSERT 超 SQLite 32,766 变量上限）；`Store::insert_audit` 单点计 `frl_audit_write_failed_total`，
  调度器审计失败不再误记调度失败或退避 30s。验证：Windows 586 passed / 7 ignored、Linux 588 passed / 7 ignored；
  写入基准（`#[ignore]`，debug 测试构建，200 条/批 × 1000 批，另计 50 批热身；环境与 commit 见 23 册 §9）：
  Windows 本机（Win10 / i7-11700 / 4 逻辑核 / 9.3 GiB）纯写 87,691 rows/s（p99 7.091 ms）/ 混 10ms 审计
  56,779 rows/s；Linux 固定 VM（Debian 13 / 4 vCPU / 3.8 GiB）纯写 252,953 rows/s（p99 1.383 ms）/ 混审计 250,651 rows/s。
- **验证口径**：本地只跑 `cargo fmt` / `clippy` / `test`，不在本地起常驻服务或跑压测；Linux 侧在固定
  VM 上跑门禁、同机 A/B 与承载 e2e。当前基线：Windows 608 passed / 7 ignored（`0.1.26`，2027-01-01；
  `0.1.25` 发布时 589 / 7）；Linux 固定 VM 上次验收 610 passed / 7 ignored（`0.1.26`，多 2 条 Unix 专属用例）。

### 4.2 待评估 / 待决策

1. **连接日志采样口径（产品/审计决策，基于 2026-12-27 落地后的写入基线再定）**：高建连速率下队列满
   即丢（已有全路径分类计数指标）；是否改为采样、哪些事件必须必达需先定口径。23 册已把「丢的是哪类、
   为什么丢」变成可观测并给出写入速率基准（debug 测试构建），是定口径的前置输入，不替它做决定。
2. **多进程 / `SO_REUSEPORT` 分片**、**单会话内部并行度（会话内多 driver）**：先明确目标规模
   （万级还是十万级并发）再决定；改协议与 yamux 封装风险高。

### 4.3 不建议现在做

- **`codegen-units = 1`（2026-12-27 评估后关闭）**：`[profile.release]` 已有 `lto = "thin"` + `strip = true`，
  热路径以系统调用拷贝、`ring`（C/汇编）与调度为主，再收窄 CGU 预期收益低于同机 A/B 判读阈值（±3%），
  却会拖慢全平台 release 构建并抬高峰值内存；不占用 VM 实测、不改默认 `codegen-units = 16`。显式 worker 线程数、
  阻塞池上限、日志默认级别同样无证据不动，不做无数据支撑的堆砌。
- **Linux 零拷贝（`splice`）与 UDP 批处理（`recvmmsg/sendmmsg`）**：两者都需要 `unsafe`/FFI，而业务 crate
  `#![forbid(unsafe_code)]`，只能走提供安全封装的新依赖（还要双平台编译验证）；且目前没有 `perf` 或
  现场 PPS 数据表明瓶颈在此（写合并后 TCP 大流与 UDP 回显都在平台期）。若现场 PPS 被打满，先只评估
  UDP 批处理，且以「白名单内的安全封装 crate」为前提，不自行写 `libc` 调用。
- 没有基线数据前的大重构（替换 yamux、重写转发层、替换加密库）。
- 引入 C/CGO 依赖或新内存分配器（与仓库红线冲突，收益未验证）。
- 重复优化已落地的保护（自适应转发缓冲、日志限流与拒绝汇总、合并锁、准入顺序、UDP 写合并）。

## 5. 记录格式约定

- 自动结果以 `tests/perf/out/result.json` 与 artifact 为准，不手工抄写。
- 手工测得的数字写入文档或变更记录时，必须同时给出：**硬件/环境、承载与构建类型、参数、
  commit/版本**；否则只作为一次性观察，不作为基线。
- 优化项落地后在本文更新状态与前后对比，详细过程记入 `docs/changes/YYYY-MM-DD.md`。

## 6. 文档关系

- 排期与验收口径：`docs/next-steps.md`
- 遗留缺陷与审查结论：`docs/full-review.md`
- 历史压测口径与数字：`docs/stress-test-m8.txt`、`docs/milestone-acceptance/`
- 逐日改动：`docs/changes/YYYY-MM-DD.md`
