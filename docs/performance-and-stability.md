# 性能与稳定性基线

> 性能与稳定性专项：运行模型、已知开销、自动化基线、暂缓项与优化清单。
> 原 `docs/next-steps.md` 中的 S7（fuzz）/ S8（24h 长稳）/ S9（性能回归基线）/ S11（端到端容量基线）
> 已剥离到本文；`next-steps.md` 只保留发布工程、告警与功能排期。历史压测数字见 `docs/stress-test-m8.txt`
> 与 `docs/milestone-acceptance/`。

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
| 锁竞争（2026-12-18 已缓解） | `Registry::streams`（每客户端在途流计数）与 `ConnectionLimiter::per_ip`（每 IP 接入连接数）原各为全局 `Mutex<HashMap>`；现各分 16 片（按 `client_id` / 来源 IP），建连准入的全局名额改 CAS 原子占位 | 跨客户端/跨来源竞争已拆开；同一客户端（或同一 IP）仍落同一分片串行 |
| 每连接固定成本 | 每流两条泵各 4 KiB 起始缓冲（连续读满倍增到 32 KiB）+ 任务/future；万级并发线性增长 | 内存与调度开销 |
| UDP 逐包处理 | 每包查表、判 ACL/Geo、过有界队列；无 `recvmmsg/sendmmsg` 批处理 | 高 PPS 时系统调用与锁开销偏高 |
| SQLite 单写者 | 连接日志、流量聚合、审计日志共用一个库；日志已做有界队列（满即丢并计数）与批量提交 | 不会阻塞转发，但高连接速率下会丢日志、存在写放大 |
| Windows 自唤醒 | 为兜底半关闭问题，长静默连接按 2s→30s 重 poll（仅 Windows 编译） | 空闲连接多时有少量定时器开销 |

## 2. 性能回归 CI（原 S9）

- **工作流**：`.github/workflows/perf.yml`，每周一北京时间 02:30（UTC 周日 18:30）定时跑，
  也可 `workflow_dispatch` 手动触发；工作流设置 `SCALE_CLIENTS="2 4"`，基线三场景后追加
  多客户端扩展性场景（本地不设该变量则跳过）。
- **脚本**：`tests/perf/perf-ci.sh`。使用 **release 构建**、**wss 承载**、**单客户端**，
  经管理面建两条隧道（TCP + UDP）；开跑前按 `stress-test-m8.txt` 同口径临时放开保护性默认值
  （`accept_rate_per_tunnel=0`、`max_streams_per_client=65535`、`max_conns_per_ip/global=65535`，
  否则默认 200 次/秒 accept 限速会把突发短连接按设计丢弃），固定参数跑 3 轮取中位：

  | 场景 | 固定参数 | 指标 |
  | --- | --- | --- |
  | TCP 大流 | 128 MiB × 8 连接 × 3 轮 | 平均吞吐（MiB/s）、耗时、CPU 秒（服务端/客户端）、字节校验一致 |
  | TCP 短连接 | 1 KiB × 6000 连接 × 3 轮 | 同上 |
  | UDP 回显 | 512 B × 10000 包 × 4 会话 × 3 轮 | 包/秒（pps）、耗时、CPU 秒、零丢包 |
  | 多客户端扩展性（可选，`SCALE_CLIENTS`） | 2 / 4 个独立客户端，每客户端 TCP 大流 128 MiB × 8 连接 × 3 轮 | 合计吞吐、相对单客户端倍数、耗时、服务端 CPU、客户端合计 CPU、各自字节校验一致 |

- **记录方式**：
  - 每轮结果写入 `tests/perf/out/summary.md`（workflow 追加到 Job Summary，可在 Actions 运行页直接看）；
  - 机器可读明细写入 `tests/perf/out/result.json`（commit、runner、内核、CPU 数、吞吐/耗时/CPU/RSS 样本）；
  - 整个 `tests/perf/out/` 作为 artifact `perf-<run_id>` 上传，保留 90 天（含失败日志）。
- **不做阈值门禁**：共享 runner 波动大，结果只作冒烟与趋势参考，不用于验收（见 §2.1）。
- **本地运行**：`cargo build --release --all && bash tests/perf/perf-ci.sh`；
  加 `SCALE_CLIENTS="2 4"` 可同时跑扩展性场景。
  脚本只依赖 release 二进制、`curl` 与常见 shell 工具；端口使用
  `18124/18180/10112/10113/19112/19113`（扩展性隧道 `10120–10123`），可用 `PORT_*` 与 `PORT_SCALE_BASE` 覆盖。
  脚本顶部自动把 fd 软上限抬到 65536（短连接并发 6000 需要每进程上万 fd；常见默认 1024 会直接
  `Too many open files`）；短连接并发不能再往上拉——回环临时端口约 2.8 万个，3 轮累计建连超过它会
  因 TIME_WAIT 耗尽越跑越慢（20000×3 实测 1.6s → 3.9s → 5.0s），6000×3 = 1.8 万留足余量。
- **同机 A/B**：`tests/perf/ab-bench.sh <A_BIN_DIR> [B_BIN_DIR]`——两套 release 二进制目录
  （如基线 `git worktree` 的构建产物与 `target/release`）交替各整跑一次 `perf-ci.sh`（默认 3 组，
  奇偶轮换先后顺序），汇总吞吐与单位 CPU（大流 ms/MiB、短连接 ms/连接、UDP µs/往返）的 A/B 中位对比到
  `tests/perf/out/ab-<UTC 时间戳>/summary.md`。`perf-ci.sh` 的 `BIN_DIR` / `OUT_DIR` 环境变量
  就是为它准备的；共享 runner 仍不用于归因，A/B 只在同一台机器上跑。
- **口径变更**：任何场景参数、轮数、承载或构建类型改动，必须同步修改本节与 `perf-ci.sh`。

### 2.1 共享 runner 数据不作基线（2026-12-20 清理）

- GitHub 托管 runner 的宿主/实例差异使同一二进制复跑波动可达 ±30% 以上（未改动路径同向变差），
  单轮跑分无法归因到具体优化：**2026-12-16 至 2026-12-20 的托管 runner 跑分表、run 流水号与
  多客户端扩展性结果表已删除**（需要时见 git 历史与 `docs/changes/`；旧记录中的「§2.1 / §2.2」
  即指这些已删除的托管 runner 数据）。
- `perf.yml` 仅保留作构建/脚本冒烟与趋势参考，不设阈值门禁、不作为验收依据；性能验收改为
  **同机 A/B**（同一台机器交替跑 baseline 与新代码，Windows 本机 / Linux 固定 VM，见 §4.1）。
- 多客户端扩展性结论（不变）：共享 4 vCPU runner 上服务端、客户端与压测进程同机争抢，2/4
  客户端吞吐停在平台期，无法区分单会话上限；待独立压测环境下再验（属 §3.1 容量基线）。

## 3. 暂缓项（当前无时间与独立设备，不阻塞发布）

### 3.1 端到端容量基线（原 S11）

- **待补内容**：在「隧道 × 客户端 × 连接」维度测 100 客户端 × 5 隧道 × 20 并发，
  记录 fd、内存、CPU、SQLite 写入放大与 WAL 增长，结论写入 `docs/stress-test-*.txt` 并回填本文。
- **为什么暂缓**：需要独立机器（避免与开发机互相干扰）与整块测试时间，2026-12-16 明确暂缓。
- **采样项（恢复时照此做）**：服务端/客户端 RSS、进程 fd 数、tokio 任务数、`active_streams`
  归零、`frl_connlog_dropped_total`、`frl.db-wal` 大小、每客户端吞吐。

### 3.2 24h 长稳 soak（原 S8）

- **待补内容**：夜间 8h/24h soak，持续短连接与长连接的混合负载，采 `RSS / fd / 任务数 /
  active_streams / WAL 大小` 时间曲线，结束断言 `active_streams = 0` 且各项无单调增长。
- **为什么暂缓**：要夜间真跑一轮才有结论，当前没有时间和设备；恢复后先做 8h，再扩到 24h。
- **现状基线**：已有分钟级压测（1200 并发 × 8 轮，见 `docs/stress-test-m8.txt`），
  只暴露短时问题，泄漏类问题需小时级。

### 3.3 协议层 fuzz（原 S7）

- **待补内容**：`cargo-fuzz` 三个 target（`frame` / `stream_head` / `udp_len`）+ 语料库，夜间跑 10 分钟；
  需要 nightly 环境与语料库积累，可作为独立 PR 提交。

## 4. 优化建议清单（待基线与容量数据后逐项评估）

### P1：低风险、不改协议与对外契约

1. **拆分热点全局锁（已落地，2026-12-18）**：`Registry::streams` 按 `client_id`、`ConnectionLimiter::per_ip`
   按来源 IP 各分 16 片；建连准入的全局名额改 CAS 原子占位（顺带收紧原先可短暂越界的全局上限）。
   语义与接口不变，新增 5 条并发/限流单测；锁竞争微基准（4 线程）约 3 倍，详见
   `docs/changes/2026-12-18.md`。端到端吞吐收益未单独归因（共享 CI runner 波动大）。
2. **引导多会话 + `RoundRobin` 选路**：`Registry` 已支持同一客户端多条会话以及主备/轮询选路；
   单客户端吞吐受单会话单 driver 限制，多会话并行是当前成本最低的突破方式。
   若要让客户端自动对同一服务器开多条会话，属产品决策，需先确认方案。
3. **评估 Linux 转发降拷贝**：先用 `perf` 与基线确认 CPU 花在拷贝还是 yamux/TLS，再评估
   `splice` 或批量读写；需 Linux 专属路径与双平台测试，不凭感觉做。
4. **UDP 批处理**：只有容量/pps 数据证明 UDP 是重点时，再给 `udp.rs` 加 `recvmmsg/sendmmsg`
   或 GSO 批量收发，压缩每包锁与任务开销。
5. **运行时与编译参数小步调优**：显式 worker 线程数、阻塞池上限、release LTO/codegen-units、
   日志默认级别，逐项用基线验证，不做无数据支撑的堆砌。

### P2：需要先决策

6. **多进程 / `SO_REUSEPORT` 分片**：可突破单进程全局表与锁的上限，但带来配置同步、
   统计汇总、管理面一致性等复杂度；先明确目标规模（万级还是十万级并发）再决定。
7. **单会话内部并行度**：一条会话一个 driver 任务是硬上限；可选路线为客户端多会话（风险低）、
   会话内多 driver（需改协议与 yamux 封装，风险高）、或提升单会话效率（依赖第 3 项）。
8. **连接日志采样口径**：高建连速率下队列满即丢弃；是否改为采样、哪些事件必须必达，
   属产品与审计口径问题。

### 不建议现在做

- 没有基线数据前的大重构（替换 yamux、重写转发层、替换加密库）；
- 引入 C/CGO 依赖或新内存分配器（与仓库红线冲突，收益未验证）；
- 重复优化已落地的保护（自适应转发缓冲、日志限流与拒绝汇总、合并锁、准入顺序）。

### 4.1 2026-12-20 运行时消耗排查与优化（已处理 / 待评估）

- **背景与口径**：从降低运行时消耗（CPU、内存、系统调用）角度只读复核热路径——TCP 逐字节、
  UDP 逐包、建连准入与常驻内存——判断瓶颈在**每字节 / 每包 / 每连接的固定开销**，而不是缺少
  并发。按「低风险快赢先行」处理，中等收益项一并落地；性能验证以同机 A/B 为准（共享 runner
  数据不作基线，见 §2.1）。
- **已处理（2026-12-20）**：
  - **TCP 逐字节**：`relay` 取消分支从每块读/写的 `select!` 移到外层（泵 future 被 drop 时
    `Progress::drop` 照常写回已传字节，取消语义不变）；转发缓冲改为自适应（起始 8 KiB，连续
    读满 2 次翻倍，上限 32 KiB）；yamux `split_send_size` 16 KiB → 32 KiB；WS 读侧直接持有
    `Bytes` 切片，去掉每消息 `to_vec`。
  - **每连接固定分配**：`Registry::pick_session_and_acquire` 不再为候选会话分配 `Vec`；
    `local_addr()` 仅在 PROXY 模式非 `none` 时调用；客户端隧道表条目改存 `Arc<TunnelEntry>`。
  - **建连准入**：`AbuseGuard::is_blocked` 增加 `AtomicBool` 快路径（无活跃封禁时零锁）。
  - **UDP 逐包**：会话热路径句柄收进单个 `Arc<SessionInner>`（每包 5 次引用计数克隆 → 1 次）；
    写任务用 `try_recv` 排空已就绪包、按 ≤64 KiB 合并成一段 `[len][payload]` 一次写出
    （`frl_proto::stream::append_udp_frame`），流上格式不变、不增加等待延迟。
  - **承载层写合并**：初版在 `YamuxSession` 加 40 KiB `BufWriter`（一帧 12B 头 + 32 KiB 体合
    一次写），复核发现发送侧每帧多一次 32 KiB `memcpy`、可能抵掉收益，**已由下面的收尾方案
    取代**（过程见 `docs/changes/2026-12-20.md`）：
    - `ws.rs`：`WsStream` 内建待发缓冲——≤12B 帧头内联 `[u8; 12]`（零分配），帧体到达按
      「头+体」总长一次性分配 `Vec`，`flush` / `shutdown` / 满 `MAX_FRAME` 时 `mem::take` →
      `Bytes::from(Vec)` 零拷贝交 tungstenite（tungstenite 自身仍拷入 `out_buffer`，省不掉）；
      单次写超 64 KiB 自动拆多条消息；`poll_shutdown` 先排空待发并 flush 再 close；每帧
      payload 拷贝 3 → 2 次。合并后 32 KiB 帧在 WSS 上是 1 条 WS 消息、3 条 TLS 记录
      （32790B → 16384+16384+22），未合并是 2 条消息 / 4 条记录；控制帧与关闭路径照常当轮
      flush，覆盖 `tcp` / `tls` / `ws` / `wss` / `httpupgrade`（`quic` 不经 yamux，无影响）。
    - 新增 `write_coalesce.rs`：`tcp` / `tls` / `httpupgrade` 走「≤12B 暂存 +
      `poll_write_vectored` 头/体一次提交」，帧体零用户态拷贝；部分写只把 body 推进量作为返回
      值、帧头推进留在内部，底层返回 0 报 `WriteZero`；`flush` / `shutdown` 先排空 pending；
      不支持 vectored（`WsStream`）时全透传，避免双重缓冲。`Prefixed` 补
      `poll_write_vectored` / `is_write_vectored` 转发，否则服务端 `httpupgrade` 经 `Prefixed`
      会被误判为不支持。
    - 平台实证：Windows `std::net::TcpStream::write_vectored([12, 32])` 一次返回 44（std 走
      `WSASend` 多 `WSABUF`，mio/tokio 同路径）；Linux 固定 VM（Debian 13，内核 6.12.73，
      4 vCPU / 3.8 GiB RAM，rustc 1.100.1）上 `LD_PRELOAD` 钩 `writev` 观测到单次
      `writev(fd, iovcnt=2, total=44, ret=44)`，均为真聚合写。
    - 同机 A/B（临时 transport 基准：yamux 单流 512 MiB × 3 轮/次，baseline 与新代码各 4 次
      交替，release，环回微基准，只作同机对比、不作 CI 基线）：

      | 环境 | raw TCP（均值 / 中位，MiB/s） | WS（均值 / 中位，MiB/s） |
      | --- | --- | --- |
      | Windows 11（4 逻辑核） | 1244 → 1387（+10%）/ 1265 → 1396 | 977 → 1052（+9.7%）/ 975 → 1070 |
      | Debian 13 固定 VM（4 vCPU） | 1312.3 → 1566.4（+19.4%）/ 1300.0 → 1521.1（+17.0%） | 1149.2 → 1220.0（+6.2%）/ 1159.8 → 1225.4（+5.7%） |

      VM 波动较大（new tcp 单轮 1226–2025），方向一致、仅作同机结论。
    - 新增单测：`ws_write_coalesces_header_and_body_into_one_message`、
      `ws_small_writes_merge_and_shutdown_flushes_pending`、`write_coalesce` 5 条（vectored
      合并 / 部分写不丢不重 / Pending 保留帧头 / flush+shutdown 排空 / 非 vectored 透传），
      并给 `yamux_frame_header_and_body_are_coalesced` 的计数包装补 vectored 转发。
    - 门禁与端到端：Windows 513 passed / 6 ignored；Linux 固定 VM 515 passed / 6 ignored
      （多 2 条 Unix 专属用例）；`tcp-e2e.sh` 的 `tls` / `wss` / `httpupgrade` 在 VM 上全过
      （4 MiB × 4 连接字节校验一致）。明细见 `docs/changes/2026-12-20.md`。
  - **短连接固定成本（同日晚续做，2026-12-20）**：
    - `relay` 新增接收已拆分两半的 `relay_halves` / `relay_halves_limited_with_cancel`；
      服务端（`tunnel/tcp.rs`、`tunnel/local.rs`）与客户端（`session/data.rs`）把 `TcpStream`
      侧改用 `into_split()`（yamux 流仍 `tokio::io::split`），去掉每连接 4 个 `Arc<Mutex<T>>`
      与每块读写一次加锁；转发缓冲起始 8 KiB → 4 KiB（倍增上限仍 32 KiB，大流多 1–2 轮读回到
      32 KiB）。
    - `StreamHead::encode_into` 写栈缓冲（新增 `STREAM_HEAD_MAX_LEN = 42`），TCP/UDP 建流不再为
      流头分配 `Vec`；`ConnLogEntry.remote` 改存 `SocketAddr`，批量写库时再格式化；TCP 准入
      `SourcePolicy::gate_verdict` 用同一份快照同时判 ACL 与国家（每连接少一次读锁 + 一次 `Arc`
      克隆）。
    - 新增单测 `relay_halves_relays_over_tcp_into_split`、`encode_into_matches_encode`、
      `gate_verdict_checks_acl_before_country`。
    - 同机 A/B（`tests/perf/ab-bench.sh`，Debian 13 固定 VM / 4 vCPU / Linux 6.12.73，release +
      wss + 单客户端；基线 = HEAD `aad0c8a` + 未提交的写合并收尾，候选 = 本批工作区；3 组交替，
      各 3 轮取中位）：TCP 短连接吞吐 14.0 → 14.8 MiB/s（+5.7%）、单位 CPU 0.1233 → 0.1217
      ms/连接（−1.3%；样本 A 0.1250/0.1217/0.1233、B 0.1250/0.1200/0.1217，在噪声内）；TCP 大流
      659.5 → 657.7 MiB/s（−0.3%）、UDP 回显 12346 → 12270 pps（−0.6%），两条未被本批改动的
      路径均持平——收益小于当前测量分辨率，短连接固定开销剩余占比已小，性能专项至此收手，
      转 0.2.0 F1。
    - 门禁与端到端：Windows 516 passed / 6 ignored（345 + 64 + 14 + 46 + 47）；Linux 固定 VM
      518 passed / 6 ignored（多 2 条 Unix 专属用例）；`tcp-e2e.sh` 的 `tls` / `wss` /
      `httpupgrade` 在 VM 上全过（无残留进程）。
- **基准口径与决策（2026-12-20）**：
  - 短连接并发 2000 → 6000（整轮约 0.4s；临时端口约束见 §2「本地运行」）；UDP 每会话
    5000 → 10000 包（整轮约 2–3s）；`perf-ci.sh` 顶部自动 `ulimit -n 65536`，新增 `BIN_DIR` /
    `OUT_DIR` 环境变量；同机 A/B 工具入仓 `tests/perf/ab-bench.sh`。
  - UDP 侧按决策停止加码：不补 `udp-bench` 流水线/突发场景，`try_recv` 写合并是否在现场景
    生效不再单独验证；每包剩余的 `now_ms()` / `last_active` 与 `cached_verdict` 读锁占比小，
    不再单独优化。
- **待处理项（按当前基线重排，2026-12-20 复盘）**：
  - **可直接做（低风险、不改协议，待排期）**：
    - **本机归属隧道 DNS 缓存**：`local.rs` 每连接仍 `lookup_host`，客户端侧已有 `DnsCache`，
      服务端需要一份带 TTL 的共享缓存（改动跨 `TunnelCtx`），单独做。
  - **等容量数据**：
    - **UDP 65 KiB 预置缓冲**：客户端下行、服务端本机会话；`recv` 截断是静默的，不能简单按需
      增长；先做「单会话 × `max_sessions`」的内存上界评估（按 8192 会话上限最坏仍约
      512 MiB/隧道），再决定缩默认上限还是改分配策略。
- **后续验收口径**：
  - 共享 runner 波动足以掩盖个位数收益：性能验收用同机 A/B（`tests/perf/ab-bench.sh`），同时看
    吞吐与单位 CPU；不再用 `perf.yml` 单轮结果归因，也不再把托管 runner 数字抄进本文。
  - `perf.yml` 只保留作构建/脚本冒烟与趋势参考；2026-12-20 起短连接 1 KiB × 6000 连接
    （整轮约 0.4s）、UDP 512 B × 10000 包 × 4 会话（整轮约 2–3s）。短连接并发受回环临时端口
    限制不再上调；需要更高精度时用多次交替取中位，而不是加大单轮并发。
  - 写合并的收益此前由临时 transport 微基准验证（raw TCP / WS 单流），端到端 `perf-ci` 不归因；
    后续性能改动仍按「同机 A/B + 单位 CPU」口径验收。
- **验证**：本地只跑 fmt / clippy / test；Linux 侧在固定 VM 上跑门禁、同机 A/B 与 3 个承载的
  e2e，不在本地起常驻服务或跑压测。

## 5. 记录格式约定

- 自动结果以 `tests/perf/out/result.json` 与 artifact 为准，不手工抄写。
- 手工测得的数字写入文档或变更记录时，必须同时给出：**硬件/环境、承载与构建类型、参数、
  commit/版本**；否则只作为一次性观察，不作为基线。
- 优化项落地后在本文更新状态与前后对比，并把详细过程记入 `docs/changes/YYYY-MM-DD.md`。

## 6. 文档关系

- 排期与验收口径：`docs/next-steps.md`
- 遗留缺陷与审查结论：`docs/full-review.md`
- 历史压测口径与数字：`docs/stress-test-m8.txt`、`docs/milestone-acceptance/`
- 逐日改动：`docs/changes/YYYY-MM-DD.md`
