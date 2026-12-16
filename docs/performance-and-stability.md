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
| 用户态拷贝 | 字节路径 `socket → relay 8 KiB 缓冲 → yamux 帧 → TLS 加密 → socket`，Linux `splice` 未使用 | 大流量 CPU 成本高于内核转发 |
| 单会话串行 | 同一客户端的多条流共享一条会话的 driver 任务与 TLS 状态 | 单客户端吞吐受单核限制，多客户端才能占满多核 |
| 全局锁 | `Registry::streams` 为全局 `Mutex<HashMap>`，`ConnectionLimiter::per_ip` 为全局 `Mutex`；流建立/释放与建连准入都要抢锁 | 高建连速率下的跨线程竞争点 |
| 每连接固定成本 | 每流两条泵各 8 KiB 缓冲 + 任务/future；万级并发线性增长 | 内存与调度开销 |
| UDP 逐包处理 | 每包查表、判 ACL/Geo、过有界队列；无 `recvmmsg/sendmmsg` 批处理 | 高 PPS 时系统调用与锁开销偏高 |
| SQLite 单写者 | 连接日志、流量聚合、审计日志共用一个库；日志已做有界队列（满即丢并计数）与批量提交 | 不会阻塞转发，但高连接速率下会丢日志、存在写放大 |
| Windows 自唤醒 | 为兜底半关闭问题，长静默连接按 2s→30s 重 poll（仅 Windows 编译） | 空闲连接多时有少量定时器开销 |

## 2. 已落地：性能回归 CI 基线（原 S9）

- **工作流**：`.github/workflows/perf.yml`，每周一北京时间 02:30（UTC 周日 18:30）定时跑，
  也可 `workflow_dispatch` 手动触发。
- **脚本**：`tests/perf/perf-ci.sh`。使用 **release 构建**、**wss 承载**、**单客户端**，
  经管理面建两条隧道（TCP + UDP）；开跑前按 `stress-test-m8.txt` 同口径临时放开保护性默认值
  （`accept_rate_per_tunnel=0`、`max_streams_per_client=65535`、`max_conns_per_ip/global=65535`，
  否则默认 200 次/秒 accept 限速会把突发短连接按设计丢弃），固定参数跑 3 轮取中位：

  | 场景 | 固定参数 | 指标 |
  | --- | --- | --- |
  | TCP 大流 | 128 MiB × 8 连接 × 3 轮 | 平均吞吐（MiB/s）、耗时、CPU 秒（服务端/客户端）、字节校验一致 |
  | TCP 短连接 | 1 KiB × 2000 连接 × 3 轮 | 同上 |
  | UDP 回显 | 512 B × 5000 包 × 4 会话 × 3 轮 | 包/秒（pps）、耗时、CPU 秒、零丢包 |

- **记录方式**：
  - 每轮结果写入 `tests/perf/out/summary.md`（workflow 追加到 Job Summary，可在 Actions 运行页直接看）；
  - 机器可读明细写入 `tests/perf/out/result.json`（commit、runner、内核、CPU 数、吞吐/耗时/CPU/RSS 样本）；
  - 整个 `tests/perf/out/` 作为 artifact `perf-<run_id>` 上传，保留 90 天（含失败日志）。
- **不做阈值门禁**：共享 GitHub runner 抖动大，结果只用于看趋势；若中位吞吐相对近期运行
  下跌超过约 15%，由人工在对应提交上复查确认。
- **本地运行**：`cargo build --release --all && bash tests/perf/perf-ci.sh`。
  脚本只依赖 release 二进制、`curl` 与常见 shell 工具；端口使用 `18124/18180/10112/10113/19112/19113`，
  可用 `PORT_*` 覆盖。
- **口径变更**：任何场景参数、轮数、承载或构建类型改动，必须同步修改本节与 `perf-ci.sh`。

### 2.1 基线记录（同口径，便于横向对比）

| 日期 | 环境 | commit / 版本 | TCP 大流 | TCP 短连接 | UDP 回显 | 结束 RSS（服务端/客户端） |
| --- | --- | --- | --- | --- | --- | --- |
| 2026-12-16 | GitHub Actions runner（Linux 7.0.0-1020-azure x86_64，4 vCPU） | `aaca414` / frl 0.1.12 | **300.8 MiB/s**（321.4 / 300.8 / 270.2；耗时 3.19 / 3.40 / 3.79s；CPU 3.73 / 4.07s） | **12.3 MiB/s**（12.3 / 12.5 / 12.2；耗时 0.16 / 0.16 / 0.16s；CPU 0.19 / 0.17s） | **20000 pps**（0.10s × 3；CPU 0.09 / 0.09s） | 37,976 KiB / 31,008 KiB |
| 2026-12-16 | 本地 Windows 11（4 逻辑核） | `200e580` + 未提交改动 | **278.0 MiB/s**（278.0 / 280.0 / 271.6；耗时 3.68 / 3.66 / 3.77s） | **2.1 MiB/s**（3.5 / 2.1 / 1.9；耗时 0.56 / 0.92 / 1.02s） | **6452 pps**（零丢包） | 23,360 KiB / 13,696 KiB |

- CI 首跑：run `49683772494`（workflow_dispatch，手动触发，作业耗时 2m36s），
  artifact `perf-49683772494` 已留存 90 天，机器可读明细以其中的 `result.json` 为准。
- 解读：Linux runner 的 TCP 大流与 Windows 本地基本同档（单客户端仍受单会话单 driver 限制）；
  短连接快约 5 倍（Linux 调度与 runner 抖动更小）；TCP 大流时服务端 + 客户端 CPU 合计约
  7.8s / 3.4s 墙钟，说明该口径下已接近单核计算受限。
- 注意：`udp-bench` 的耗时只保留两位小数，CI 上约 0.10s 的三轮 pps 相同（20000），
  短耗时下 pps 只能作粗略趋势；需要精细对比时先把 `UDP_COUNT` 调大或改脚本精度（口径变更须同步本节）。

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

1. **拆分热点全局锁**：把 `Registry::streams`（按 `client_id` 分片）与 `ConnectionLimiter::per_ip`
   （按 IP 分片或每 worker 一份）改掉单一全局 `Mutex`；先看基线/火焰图确认锁竞争占比，再动手。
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
- 重复优化已落地的保护（8 KiB 缓冲、日志限流与拒绝汇总、合并锁、准入顺序）。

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
