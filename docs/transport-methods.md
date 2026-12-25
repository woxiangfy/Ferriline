# 接入方式对比与选型（WSS / TLS / HTTP 升级 / QUIC / 明文 WS / 明文 TCP）

> 本文回答两个问题：**这六种接入方式各自是什么、有什么特性**，以及**什么场景该勾哪几种**。
> 协议帧、鉴权与安全策略细节见 [协议设计](implementation-plan/02-protocol.md) 与 [安全设计](implementation-plan/05-security.md)；
> 部署端口与防火墙见 [部署手册](deployment.md)。
>
> 代码事实来源（2026-12-11 核对）：`crates/proto/src/carrier.rs`（方式元数据）、
> `crates/transport/src/endpoint.rs`（单端口协商）、`tls.rs` / `ws.rs` / `httpupgrade.rs` / `quic.rs`、
> `crates/client/src/session.rs`（拨号）、`crates/server/src/bridge/`（准入与会话）。

## 1. 先理解模型：方式挂在接入点（端口）上

- **一个接入点 = 一个监听地址 + 一张方式勾选表**（`bridge_endpoints.methods`）。管理员的心智模型是「在防火墙上开一个口子」，不是「每种协议开一个口子」。
- **勾了 `quic` 就占这个端口号的 UDP，勾了其它任一方式就占 TCP**。两个端口空间独立，所以同一个端口号上 TCP 与 UDP 可以同时服务（默认接入点 `0.0.0.0:8024` 即如此）。
- **TCP 面上五种方式共用一个 socket**，accept 后只看连接自身内容判定，不看端口：

```mermaid
flowchart TD
    A[TCP accept] --> B{peek 首字节}
    B -->|0x16 TLS ClientHello| C[TLS 握手]
    C --> D{ALPN}
    D -->|frl/1| E[裸 tls]
    D -->|http/1.1| F[读 HTTP 请求头]
    B -->|G 明文 HTTP| F
    B -->|其它字节| G[裸 tcp + yamux]
    F --> H{有 Sec-WebSocket-Key?}
    H -->|有| I[wss / 明文 ws]
    H -->|无| J[httpupgrade]
```

- **握手路径是服务器级设置**：所有接入点共用 `/ws/<hex>`，随接入码下发，不是普通配置项。路径或方式不匹配时，HTTP 族按伪装策略回 `nginx 404/401` 或直接断开（`Decoy`），不把扫描流量当承载。
- **未勾选的方式不降级**：接入点没勾就明确拒绝，客户端看到握手失败后换下一种方式，而不是被悄悄当成别的方式。
- **接入码只声明 `wss` / `httpupgrade` / `quic`**（`carrier::advertised`）。裸 `tls` 与明文 `ws` / `tcp` 仍可实现、可显式勾选，但不进接入码，只用于调试或受控内网。
- **安全默认值**：`strict` 预设只放行加密通道；明文 `ws` / `tcp` 默认不允许携带 token（`allow_plaintext_token = false`，只能改 TOML）。**是否加密以握手事实为准**（TLS 是否真的完成），不按方式名判断——未加密的 HTTP Upgrade 与 `httpupgrade` 同名，同样按明文处理。
- **热生效**：管理面保存会重建监听；CLI 改完需在管理面点「重载监听」（或 `POST /api/endpoints/reload`）。改监听地址或方式集合会断开该端口上的在线会话，客户端自行重连到其余接入点。

## 2. 六种方式速查

| 方式 | 界面标签 | 传输 | 加密 | 新建接入点默认勾选 | 写入接入码 | 客户端尝试顺序（rank） |
| --- | --- | --- | --- | --- | --- | --- |
| `wss` | WSS | TCP + TLS + WebSocket | 是 | 是 | 是 | 1（TCP 族第一） |
| `tls` | TLS | TCP + TLS（ALPN `frl/1`） | 是 | 否 | 否 | 2 |
| `httpupgrade` | HTTP 升级 | TCP + TLS + HTTP/1.1 Upgrade | 是 | 是 | 是 | 3 |
| `quic` | QUIC | UDP + QUIC | 是 | 是 | 是 | 4（UDP 族唯一） |
| `ws` | 明文 WS | TCP + 明文 WebSocket | 否 | 否 | 否 | 8 |
| `tcp` | 明文 TCP | TCP | 否 | 否 | 否 | 9 |

> 默认勾选按 `default_methods()`（`wss` / `httpupgrade` / `quic`）：首次播种的 `default` 接入点与新建接入点一致，裸 `tls` 需显式勾选。
> 排序用于客户端在同一传输族内的尝试顺序；`quic` 独立成族，与 TCP 族**并行**持有会话，不是串行 fallback。

## 3. 逐个说明

### 3.1 WSS：公网默认首选

**是什么**：TCP 上先做 TLS 1.3 握手（ALPN 标准 `http/1.1`），再发一个标准的 HTTP GET 升级为 WebSocket，之后在 WS 二进制帧里跑 yamux。

- **加密与身份**：TLS 1.3 + 证书 SPKI pin（随接入码下发），不依赖系统 CA，也不校验证书链与域名。自签证书即可。
- **伪装性最好**：ClientHello 与普通 HTTPS 一致；路径不匹配或方式未勾选时返回假 nginx 页面，普通扫描看到的是「一台站点」。
- **兼容性最好**：Nginx / Caddy / CDN / 企业代理通常只放行 443，WSS 是它们最常支持的长连接形态。
- **帧开销**：WS 二进制帧头 + 客户端掩码，单帧上限 64 KiB（客户端按 32 KiB 块写，避免触发分片）。这是它比 HTTP 升级慢的原因。
- **典型代价**：本机实测相对裸 TCP 约 88–95%；历史 Windows 单连接基线约 55 MiB/s（见第 8 节）。

**适合**：公网默认、只开放 443、域名 + CDN/反代前置、需要「看起来像正常网站」的场景。
**不适合**：追求极致吞吐的大流量直连（用 HTTP 升级）；需要 UDP 弱网优势时（加 QUIC）。

### 3.2 TLS：最快的加密方式，也是最容易被认出的

**是什么**：TCP 上直接做 TLS 1.3（ALPN 自定义 `frl/1`），握手完成后就是 yamux，没有 HTTP 层、没有路径校验。

- **开销最低**：只有 TLS 记录头 + AEAD，相对裸 TCP 约 92–97%。
- **没有伪装层**：ALPN `frl/1` 在 ClientHello 里明文可见，主动探测/协议指纹设备可以直接识别；这也是它**不进接入码、不作为新建接入点默认值**的原因。
- **排障价值高**：能单独验证「TCP 通不通、证书 pin 对不对、yamux 起不起得来」，把 HTTP 层的变量全部排除。
- **建连成本**：完整 1-RTT TLS 握手；本项目未启用 0-RTT / 会话复用，每次重连都重新握手。

**适合**：本机或内网直连排障、证书与 pin 问题定位、性能基线、外层已有加密隧道（WireGuard/IPsec）时。
**不适合**：直接暴露在公网且存在主动探测/协议识别；需要过 CDN 或只放行 443 的网关。

### 3.3 HTTP 升级：去掉 WebSocket 壳，吞吐最好

**是什么**：TLS 1.3（ALPN `http/1.1`）之后，发一次 `GET` + `Connection: Upgrade` / `Upgrade: websocket`，服务端回 `101 Switching Protocols`，**之后就是裸字节通道**（没有 WS 帧、没有掩码、没有 ping/close 帧），再跑 yamux。

- **比 WSS 省**：省掉 WS 帧头与客户端掩码，大流量场景更划算；历史 Windows 单连接基线约 97 MiB/s，接近裸 TCP。
- **配置与 WSS 同源**：反代侧同样是 `proxy_http_version 1.1` + `Upgrade` 头，一套 Nginx 配置可同时服务两者。
- **服务端如何区分**：请求头里**有没有 `Sec-WebSocket-Key`**。有 → WSS；没有 → HTTP 升级。这是真实协议差异，不是猜测。**是否加密另看 TLS 握手是否真的完成**：没有 TLS 的 HTTP Upgrade 虽然也叫 `httpupgrade`，但按明文通道处理（`strict` 拒绝、默认不允许带 token）。
- **限制**：请求头上限 8 KiB、握手超时 10 s；客户端只以 TLS 拨号（不存在「明文 HTTP 升级」的客户端路径）。
- **兼容性比 WSS 窄**：部分 CDN/网关只认标准 WebSocket 握手，对「只有 Upgrade 头、没有 WS Key」的请求会直接拒绝。上 CDN 前必须实测。

**适合**：自建 Nginx/直连、大流量、公网默认组合中的吞吐主力。
**不适合**：只支持标准 WebSocket 的 CDN/托管网关；不确定中间设备行为时先保留 WSS 兜底。

### 3.4 QUIC：UDP 上的第二条腿

**是什么**：UDP 上跑 QUIC（TLS 1.3，ALPN `frl/1`，同一套 SPKI pin），一条连接即一条会话，控制流与每条业务流各占一个原生双向流——**不再套 yamux**，避免双重多路复用。

- **无 TCP 队头阻塞**：每条业务流独立，一条慢流不拖住其它流；弱网/丢包下相对 TCP 有明显优势（设计口径：5% 丢包下反超 TCP）。
- **同端口并存**：与 TCP 方式共用端口号，但走 UDP，防火墙/安全组必须单独放行 UDP。
- **快速失败**：客户端 QUIC 握手超时 3 s，UDP 被阻断时不会挂死，立刻回去走 TCP 族。
- **回收及时**：`max_idle_timeout = 20s` + 8 s keep-alive，被强杀（`kill -9`、断网）的客户端约 20 s 内回收；keep-alive 同时维持 NAT 映射。
- **未做的能力**：0-RTT、连接迁移尚未实现；换网（Wi-Fi ↔ 4G）仍按新连接处理。
- **典型代价**：历史 Windows 单连接基线约 52 MiB/s；很多企业网、酒店网络、部分云安全组默认封 UDP，CDN 基本不支持 QUIC 回源。

**适合**：弱网、移动网络、跨境高丢包链路、TCP 被限速或抖动明显的场景；也是公网默认组合中的并行第二路。
**不适合**：确认 UDP 不通的环境；要求所有流量经过只支持 TCP 的 CDN/WAF。

### 3.5 明文 WS：只给受控内网

**是什么**：TCP 上直接明文 HTTP 升级为 WebSocket，帧格式与 WSS 相同，但没有 TLS。

- **不加密**：token 与业务字节全程明文。默认配置下服务端会以 `plaintext_denied` 拒绝携带 token 的会话，除非 TOML 打开 `allow_plaintext_token`。
- **`strict` 预设直接禁**：只放行加密方式。
- **不进接入码**：只能手工勾选，并用 `--carrier ws` 等调试参数连接。

**适合**：完全隔离的内网、本机抓包调试、外层已有加密隧道。
**不适合**：任何跨公网、跨不可信网络的场景。

### 3.6 明文 TCP：最简、最快的调试通道

**是什么**：裸 TCP 直接跑 yamux，没有 TLS、没有 HTTP、没有路径。

- **性能基线**：每字节开销最小，历史本机约 101.6 MiB/s（把 100% 作为比较基准）。
- **服务端判定最宽**：首字节既不是 `0x16` 也不是 `G` 时，只要端点勾了 `tcp`，就按 yamux 字节流处理。因此公网勾 `tcp` 会把大量扫描/乱码流量放进 yamux 层，只适合受控网络。
- **同样受明文限制**：默认拒绝携带 token（`allow_plaintext_token=false`），`strict` 下禁用，不进接入码。

**适合**：本机性能基线、内网排障、外层已有加密链路。
**不适合**：公网暴露；与 `ws` 一样，不建议作为生产接入方式。

## 4. 横向对比

| 维度 | WSS | TLS | HTTP 升级 | QUIC | 明文 WS | 明文 TCP |
| --- | --- | --- | --- | --- | --- | --- |
| 传输 / ALPN | TCP / `http/1.1` | TCP / `frl/1` | TCP / `http/1.1` | UDP / `frl/1` | TCP / 明文 HTTP | TCP / 无 |
| 加密 | TLS 1.3 | TLS 1.3 | TLS 1.3 | QUIC(TLS 1.3) | 无 | 无 |
| 多路复用 | yamux | yamux | yamux | QUIC 原生流 | yamux | yamux |
| 建连额外 RTT | +1（TLS + HTTP Upgrade） | +1（TLS） | +1（TLS + Upgrade） | +1（QUIC 握手） | 0（明文） | 0 |
| 每字节开销 | WS 帧 + 掩码 | TLS 记录 | 仅 TLS 记录 | QUIC 包头 | WS 帧 + 掩码 | 最小 |
| 可过 443 / 反代 | 最好 | 一般（自定义 ALPN） | 较好（网关需支持 Upgrade） | 差（需 UDP） | 一般 | 差 |
| 主动探测下的可识别性 | 低 | 高（ALPN 特征） | 低 | 中（UDP 特征） | 高 | 高 |
| 弱网 / 丢包表现 | 一般 | 一般 | 一般 | 最好 | 一般 | 一般 |
| 默认勾选 / 进接入码 | 是 / 是 | 否 / 否 | 是 / 是 | 是 / 是 | 否 / 否 | 否 / 否 |
| 主要用途 | 公网默认 | 排障、基线 | 大流量 | 弱网第二路 | 内网调试 | 本机基线 |

## 5. 场景怎么选

| 场景 | 推荐组合 | 理由与备注 |
| --- | --- | --- |
| 公网单端口（默认） | `wss` + `httpupgrade` + `quic` | 默认就是这套；防火墙同时放行 TCP 与 UDP；TCP 面 `wss` 先试、`httpupgrade` 兜底，`quic` 并行 |
| 只开放 443 / 有域名与反代 | `wss`（+ 网关支持时加 `httpupgrade`） | WSS 与正常站点最像；Nginx/Caddy 前置按 Upgrade 配置；`quic` 视 UDP 是否放行决定 |
| 挂 CDN | 只勾 `wss` | **非本项目目标拓扑（见 §5.1）**：仅当「客户端出网只能 443 + 域名」时才成立，且 pin 体系不成立 |
| 自建 Nginx、追求吞吐 | `httpupgrade` 为主 + `wss` 兜底 + `quic` | HTTP 升级省掉 WS 帧与掩码；保留 WSS 防止个别网关拒绝无 Key 的 Upgrade |
| 弱网 / 移动网络 / 跨境 | `quic` 必开 + `wss` 兜底 | QUIC 无队头阻塞、丢包表现好；UDP 若被阻断，客户端 3 s 内快速失败转 TCP |
| 内网隔离 / 已有加密隧道 | `ws` 或 `tcp` + `allow_plaintext_token = true` | 只在确实可信的链路里开放；`strict` 预设不允许，需降级安全预设 |
| 排障：怀疑 TLS/证书/pin | 单勾 `tls`，客户端用裸 token + `--carrier tls --pin sha256:…` | 排除 HTTP 层与路径变量；确认后再恢复加密 HTTP 方式 |
| 排障：怀疑协议栈/转发 | 单勾 `tcp`，内网直连 | 最少的封装层；确认 yamux 与隧道正常后再逐层加回 TLS/HTTP |
| 被动探测风险高的公网 | 只勾加密方式，路径保密，保留伪装响应 | 不要公网开 `tls`（ALPN `frl/1` 可被识别）与明文方式；必要时 `frl endpoint rotate-path` 轮换路径 |

### 5.1 为什么「挂 CDN」不是本项目目标拓扑

CDN 只解决一种情况：**客户端出网受限，只有 443 + 一个普通域名能过，而服务端的 `ip:port` 过不去**。此时链路从「客户端 → 服务端」变成「客户端 → CDN 边缘 → 回源 → 源站」，代价是五条硬伤：

| 断点 | 原因 | 影响 |
| --- | --- | --- |
| **SPKI pin 失效** | 边缘用自己的证书终止 TLS，回源另起一条连接 | 接入码内自签 pin 对不上，只能改成域名 + 公共 CA，丢掉「零配置、自签、pin」的设计 |
| **QUIC 不可用** | CDN 只代理 TCP/HTTP，不转 UDP | TCP 族 + UDP 族并行的模型退化为单族 |
| **`httpupgrade` 常被拒** | 请求无 `Sec-WebSocket-Key`，多数 CDN 不认 | 只能勾 `wss` |
| **真实源 IP 丢失** | 服务端看到的 peer 是 CDN 回源节点 | IP 白名单与数据面 geo ACL 失效；反代 / CDN 场景需前置层自己传递真实来源，或让隧道开启 PROXY protocol 注入（见 [部署手册](deployment.md)「让内网服务看到真实访客 IP」） |
| **条款风险** | 主流 CDN 禁止「非网站流量 / 代理 / VPN」用途 | 可能被限速或封号，这是最硬的一条 |

**不适用**：服务端有固定公网 IP 且端口自选（本项目默认部署形态，不存在那道关卡）；服务端在家宽后面无公网 IP（CDN 回源同样连不到，需要的是反向隧道而非 CDN）；**自建 Nginx/Caddy 反代**（证书仍是自己的，pin 成立，与本节的 CDN 不是一回事，反代示例见 [部署手册](deployment.md)）。

**判据**：只有存在「不由自己控制的那道出网关口」时 CDN 才有价值；客户端与服务端都在自有控制域内时，它是纯负收益——也正因如此，专为 CDN 存在的 `h2` / 流式 HTTP 承载对本项目没有采纳理由（口径同 [00-overview §2.3](implementation-plan/00-overview.md)）。

## 6. 客户端如何选、什么时候切

客户端不「探测能力」，完全按接入码里的方式集合与 `--server` 地址列表执行：

1. 按方式拆成传输族：**TCP 族在前（`wss` → `httpupgrade`），UDP 族在后（`quic`）**；同一地址内两族**并行**各持一条会话。
2. 族内按顺序尝试；某方式被接入点拒绝（未勾选、路径/ALPN 不匹配）属于确定性失败，**200 ms 后立刻换族内下一个**，不等网络重试。
3. 网络类失败（连接被拒、超时、握手超时）按连续 3 次失败后才换候选。
4. 一族候选全部被拒 → 指数退避（1 s → 30 s）后重试；整台服务器的地址全部不可用才切下一个 `--server` 地址。
5. 鉴权失败（token 无效/过期/停用）与协议版本不兼容**不切换**，分别做 60 s → 30 min 与 5 min 长退避，等待人工修正。
6. 服务端 `HelloAck.carriers` 回传本接入点勾选的**全部**方式（含 `quic`，不因当前会话走 TCP 还是 QUIC 而裁剪）；客户端据此停掉「本接入点未启用任何候选」的传输族，不再白试已取消的方式（旧接入码里的 `quic` 在服务端取消后最多因一次握手前的竞态重试到首次 `HelloAck`）。
7. 会话稳定 10 分钟后重置退避与失败计数，避免一次抖动导致长期降级。

> 地址级切换阈值（ADR-016）：8 s 内无任何会话建立、全部承载被拒、连续 3 次建连失败、或 60 s 内断开 3 次 → 切下一个地址；仍有会话在线时，另一族失败不触发切换；切到后面的地址后不主动切回。

## 7. 配置与验证速查

```powershell
# 查看接入点与服务器级握手路径
frl endpoint list

# 新增一个只开 443 的接入点（TCP 面 WSS + HTTP 升级；如需 QUIC 再加 quic）
frl endpoint add --name ap443 --listen 0.0.0.0:443 --methods wss,httpupgrade

# 修改已有接入点的方式集合（覆盖原集合；id 见 endpoint list）
frl endpoint methods 1 wss,httpupgrade,quic

# 路径被扫到时的应急轮换（所有旧接入码立即失效）
frl endpoint rotate-path
```

- CLI 改完需在管理面点「重载监听」（或 `POST /api/endpoints/reload`）才生效；管理面保存会自动重建监听。
- 接入码里的方式集合是**发码时的并集**：新增方式后要给客户端重新发码，旧码不会自动感知新方式。
- 防火墙：勾了 `quic` 必须放行同端口 **UDP**；只放行 TCP 时客户端会自动走 TCP 族。
- 冒烟：

```bash
cargo build --all
CARRIER=wss tests/e2e/tcp-e2e.sh          # 换 tls / ws / httpupgrade / tcp 同理
tests/e2e/access-point-e2e.sh             # 单端口多方式 + 同端口 UDP quic + 热重建
```

## 8. 性能基线（历史数据，仅供相对比较）

M4 阶段在 Windows 本机、单连接 100 MB、校验一致的前提下测得：

| 方式 | 吞吐 | 备注 |
| --- | --- | --- |
| `tcp` | 101.6 MiB/s | 明文，比较基准 |
| `httpupgrade` | 97.3 MiB/s | 加密方式中最快，接近裸 TCP |
| `tls` | 85.1 MiB/s | 裸 TLS；与 `httpupgrade` 同档，绝对值受当时实现影响 |
| `ws` | 64.2 MiB/s | 明文，含 WS 帧开销 |
| `wss` | 55.0 MiB/s | 默认公网方式 |
| `quic` | 52.0 MiB/s | UDP，本机无丢包时不占优，弱网才是主场 |

> 绝对值会随版本、机器、系统与实现优化漂移（例如后续 relay 统计与缓冲调整改变了 e2e 数字）。**做容量规划请在同一版本、同一机器、同一参数下重测**；跨版本只比较相对关系。

## 9. 常见问题

| 现象 | 原因 / 处理 |
| --- | --- |
| 客户端日志「QUIC 建连失败」后转 TCP | UDP 被防火墙/安全组/运营商阻断；放行同端口 UDP，或接受自动回退 |
| 挂 CDN 后 `wss` 正常、`httpupgrade` 握手失败 | CDN 只认标准 WebSocket（要求 `Sec-WebSocket-Key`）；该场景只勾 `wss` |
| 普通浏览器/扫描器访问接入点看到 nginx 404 | 伪装响应（`Decoy`）生效，属预期；不是错误 |
| 「明文承载不允许携带 token」 | 用了 `ws`/`tcp` 等明文方式；改用加密方式，或在 TOML 打开 `allow_plaintext_token`（不推荐公网） |
| 「该承载未在接入点启用」/握手直接断开 | 端点没勾该方式，或路径不匹配；检查 `frl endpoint list` 与接入码是否最新 |
| 新增方式后客户端仍只用旧方式 | 接入码里的方式集合是发码时快照；重新发码 |
| 取消方式后客户端日志仍刷「QUIC 建连失败」 | 新客户端在收到首个 `HelloAck.carriers` 后会停掉未启用的传输族；旧客户端 / 旧服务端需重新发码或双端升级到同一版本 |
| 改了端口/方式后在线连接全断 | 预期行为：监听重建会断开该端口会话，客户端自动重连其余接入点；建议先加新接入点再停旧的 |
| 公网 `tls` 很快被阻断 | ALPN `frl/1` 是可识别特征；公网改用 `wss` / `httpupgrade` / `quic` |
| 想知道「哪个接入方式在失败、为什么」 | 看 `<入口前缀>/v1/metrics`（Bearer，scope `metrics:read`）的 `frl_carrier_handshake_failed_total{carrier,reason}`：`rejected` = 端点未勾该方式或路径/ALPN 不匹配（多为接入码过期），`timeout` = 中间设备或 UDP 被阻断，`tls` = 证书/pin 或 ALPN 协商失败 |

## 10. 相关文档

- 接入点与方式模型：[架构设计 · ADR-014/015/016](implementation-plan/01-architecture.md)
- 承载矩阵与开销口径：[协议设计](implementation-plan/02-protocol.md)
- 安全预设、明文 token 与伪装策略：[安全设计](implementation-plan/05-security.md)
- 端口、防火墙与反代示例：[部署手册](deployment.md)
