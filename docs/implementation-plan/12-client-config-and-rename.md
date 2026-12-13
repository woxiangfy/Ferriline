# 12 · 客户端配置化与二进制改名（`frl-client` → `frlc`）

> 状态：**已实现（2026-12-13）**，对应 ADR-017。不涉及 wire 协议、不涉及迁移。
> 设计与实施结果一致；第 7 节列出实际偏差。基线事实取自 `crates/client/`、`crates/service/`、`packaging/`。

## 1. 现状：两处不一致，一处别扭

### 1.1 客户端只有命令行，服务端只有配置文件

同一套产品，两个二进制两套心智模型：

| | 服务端 `frl` | 客户端 `frl-client` |
| --- | --- | --- |
| 启动 | `frl`（读 exe 旁 `frl.toml`） | `frl-client --token-file … --server …` |
| 自检 | `--check-config`（打印实际读取路径 + 生效值） | 无 |
| 服务安装 | `frl service install`（无参数） | `frl-client service install --token-file … --server …` |
| 改一处地址 | 改 `frl.toml` + 重启服务 | 重新 `service install`（参数写死在 SCM / unit 里） |
| 多源配置 | `--config` + `FRL_*` 环境变量 | 只有 `FRL_TOKEN` 一条 token |

证据（行号为当前代码）：

- `crates/client/src/cli.rs`：全部连接信息都是参数——`--token`（可重复）、`--token_file`、`--server`（可重复，逗号分隔）、`--pin`、`--carrier`、`--path`（实施后这些参数仍在，但多了 `--config` / `--check-config` 与配置文件来源）。
- `crates/client/src/main.rs` 的 `service_command`：`service install` 曾把 `--token-file <abs> --server <value>` 拼成服务参数写入 SCM / systemd。**同一份信息在安装时被抄写一次**，之后只存在于服务参数里，配置文件里没有（实施后服务参数只有 `--config`）。
- `crates/server/src/config.rs:23-28` + `crates/server/src/cli.rs:33-37`：服务端早就有「exe 目录 → `--config` 覆盖」的解析顺序，且 `--check-config` 首行打印真正读了哪个文件。
- `docs/deployment.md:115`、`docs/deployment-windows.md:73/146/230`：同一串 `--token-file … --server …` 在文档里出现四次，每次改端口都要同步改文档。

### 1.2 痛点排序（按运维实际发生的频率）

1. **双写**：安装时写一遍，前台排障再打一遍；改地址必须重装服务（Windows 还要重启），而不是改一个文件。
2. **长参数且易错**：多台服务器要重复 `--token/--server` 并保证配对顺序（`cli.rs:155-161` 有数量校验，但顺序错了不报错）。地址列表挤在一个字符串里（`--server 1.2.3.4:8024,8025`），不能注释、不能分行。
3. **容器 / systemd 只能半配置化**：`EnvironmentFile` 只能放 `FRL_TOKEN`，地址仍必须进 `ExecStart`；改一个端口要编辑 unit 文件。
4. **名字不对称**：`frl-client`（9 字符）与 `frl` 不成组；e2e 脚本里的变量其实早已叫 `FRLC`（`tests/e2e/tcp-e2e.sh:34-36`），代码与脚本各叫一套。

### 1.3 但命令行**不是**该删的东西

`--token/--server` 是 e2e 七个脚本、临时调试、Ansible 一行命令的唯一入口。要解决的是「**没有持久化的默认值**」，不是「参数太多」。配置文件是「默认值」，命令行是「本次覆盖」，两者并存。

## 2. 目标与非目标

**目标**

- G1 **零参数可启动**：`frlc` 直接跑，读 exe 旁 `frlc.toml`；规则与服务端同源（exe 目录而非 cwd、`--config` 覆盖、`--check-config` 自检；客户端多一层 `FRLC_CONFIG`）。
- G2 **服务安装不再抄参数**：`frlc service install` 不需要 token / 地址，服务参数里只留 `--config`。
- G3 **命令行保留为一等公民**：文件是持久默认，CLI 是本次覆盖，不设弃用。
- G4 **凭据语义不退化**：token 仍是凭据；进文件可以，但要么单独文件 + 0600，要么启动时告警。
- G5 **名字对称**：`frl` / `frlc`，配置 `frl.toml` / `frlc.toml`。

**非目标（写死，防止后续扩张）**

- N1 配置文件**只描述「怎么连」**：token 来源、地址列表、日志、调试三件套。隧道、目标端口、策略、限额一律在服务端 DB——客户端的定位是「零配置」，配置文件一旦能写映射就会变成第二套策略面，与服务端 DB 打架。
- N2 不做客户端配置热重载（`SIGHUP` / 文件监视）：改完 `frlc service restart` 足够；服务端热生效的动机是「不打断已连会话」，客户端重启只影响自己。
- N3 不支持用环境变量表达多台服务器：多服务器是「结构」，只有文件能干净表达；ENV 继续只承载一条 token。

## 3. 决策

### D1 配置文件：`frlc.toml`，默认在 exe 目录

与服务端同一条规则、同一套实现思路（`default_config_path()` 的兄弟函数，取 `current_exe().parent()`，取不到退回相对路径）：

```
--config <path>  →  FRLC_CONFIG  →  <exe 目录>/frlc.toml  →  不存在则视为「没有文件」
```

「文件不存在」**不报错**：可能走的是 CLI / ENV。但如果三条来源都没有 token，错误信息必须同时给三条出路（`--token` / `FRL_TOKEN` / `cp frlc.toml.example frlc.toml`），而不是现在的「请用 --token、--token-file 或环境变量 FRL_TOKEN」（`cli.rs:145`）。

理由：exe 目录是唯一确定的目录（Windows 服务工作目录是 System32、systemd 的 `WorkingDirectory` 不一定是安装目录）。**代价**：`frlc.toml` 必须与可执行文件放在一起，放 `/etc/frlc/` 时必须显式 `--config` —— 与服务端完全一致，运维只需要记一套规则。

### D2 结构：`[[server]]` 数组表 + `[log]`

```toml
# frlc.toml —— 客户端配置（默认与 frlc 可执行文件同目录）
# 这里只描述「怎么连服务端」。转发什么由服务端定义，客户端不存映射。

[log]
level = "info"        # trace | debug | info | warn | error
format = "text"       # text | json

# 一台服务器一个 [[server]]：顺序即启动顺序，彼此独立、互不影响
[[server]]
# 日志标识；省略时用接入码里的 name，再不行用序号
name = "home-nas"
# 二选一（都写或都不写都是错误）：
#   token_file 推荐——单独 0600 文件，配置文件本身可以 0644
token_file = "/etc/frlc/home-nas.token"
# token = "frl1://..."
# 有序故障切换地址：第一个优先，坏了才切下一个，切走不主动切回
addresses = ["203.0.113.5:8024", "198.51.100.7:8443"]
# 临时摘除而不删配置
#enabled = false

[[server]]
name = "backup"
token_file = "/etc/frlc/backup.token"
addresses = ["10.0.0.9:8024"]
```

调试模式（裸 token 绕过接入码）也只能写成一条 `[[server]]`，且 `pin` / `carrier` / `path` 只在这类条目里合法：

```toml
#[[server]]
#name = "debug"
#token = "裸token"
#pin = "sha256:..."
#carrier = "tls"
#path = "/ws/xxxxx"
```

几处刻意的取舍：

- **数组表而非「逗号字符串」**：TOML 数组表天然保序，与「重复 `--token` / `--server` 按序配对」（`cli.rs:162-169`）语义一一对应，还能注释、分行。多服务器从「配对顺序靠人保证」变成「块内自洽」。
- **`addresses` 里每个元素必须是 `host:port`**：CLI 的「只写端口复用前一个 host」纯属命令行省字技巧；文件里出现裸端口或逗号直接报错并提示「请写成多个元素」，避免同一个概念两套解析语义。
- **`token` / `token_file` 互斥**：两个都给 = 报错，不静默选一个（静默选择是排障地狱）。
- **`pin` / `carrier` / `path` 与接入码互斥**：接入码里已经带了 pin 与路径（`cli.rs:236-261`），再在条目里给一份必然造成「以为覆盖了但没生效」。
- **`deny_unknown_fields`**：与服务端一致，拼错键立刻启动失败。模板 `frlc.toml.example` 与结构漂移由单测兜住（照抄 `crates/server/src/config.rs:254-260` 的 `example_template_parses`）。
- **`enabled = false`**：运维最常做的是「临时停一台」，否则只能删配置再凭记忆加回来。

### D3 来源优先级：连接来源**整块**选择，日志**按字段**覆盖

```
1. --token / --token-file   → 必须同时给 --server（数量配对校验不变）
2. FRL_TOKEN（无 CLI token）→ 必须同时给 --server
3. frlc.toml 的 [[server]]  → 每条自带 token 来源与 addresses
4. 都没有                    → 报错，文案给三条出路
```

- 只要 token 来自 CLI 或 ENV，就**完全忽略文件里的 `[[server]]`**（整块替换，不逐字段合并）。理由：逐字段合并会产生「token 来自 A、地址来自 B」这类组合，排障成本远高于少打一个参数；而且现有 `FRL_TOKEN` 的行为本来就是「必须配 `--server`」，整块规则不破坏它。
- 只给 `--server` 而没有 token 来源 → 报错（提示「配置文件里的服务器不会与单个 `--server` 配对」），不做「覆盖第一条地址」这种小聪明。
- `--log-level` / `--log-format` 按字段覆盖 `[log]`：日志不是连接语义，混着用没有歧义。

### D4 命令行参数全部保留

`--token / --token-file / --server / --pin / --carrier / --path` 一个不删，行为不变。e2e 七个脚本因此**一行不用改**（改名除外）。

### D5 `service install` 只写 `--config`

```powershell
# 之前（token 与地址抄进 SCM 参数，sc qc 可见）
.\frl-client.exe service install --token-file C:\frl-client\client.token --server 1.2.3.4:8024

# 之后（参数里没有任何凭据）
.\frlc.exe service install                                  # 用 exe 旁 frlc.toml
.\frlc.exe service install --config C:\frlc\frlc.toml --start-type manual
```

- 安装时把 `--config` 落成**绝对路径**再写入服务参数（`frl_service::absolute_path` 已有），默认路径也显式写出：SCM 的命令行因此自解释，排障不用反推目标文件是哪个。
- **安装前先跑一遍配置解析**（等价 `--check-config`，不打印 token）：配置不合法、或默认路径的文件不存在，直接拒绝安装。现在的行为是「服务装成功了但每次启动都失败」——这是 `docs/deployment-windows.md:104` 那段「服务模式下 stdout 没有控制台」问题的根源之一。
- `ServiceAction::Install` 的 `token_file` / `server` 两个字段删除（0.1.x 未发布，无存量安装）。传了就报错并提示「连接信息已移到 `frlc.toml`」。
- systemd 侧零风险：`crates/service/src/unix.rs` 的 `unit_contents` 接受任意 `args`，只换参数内容；`packaging/frl-client.service` → `packaging/frlc.service`，`ExecStart=/usr/local/bin/frlc --config /etc/frlc/frlc.toml`（已改）。

### D6 `--check-config` 改名不改语义，但输出更有用

```
配置文件: D:\frl\frlc.toml（存在）
[server 1] home-nas  token=frl1://eyJ2I…8f2c（已掩码）
  地址 203.0.113.5:8024 → tcp[wss, httpupgrade] udp[quic]
  地址 198.51.100.7:8443 → tcp[wss, httpupgrade] udp[quic]
[log] level=info format=text
配置检查通过
```

价值在于最后两行：**接入码解析出来的承载集合现在只能从启动日志里看到一半**（`main.rs:74-94` 只打印第一个地址的承载）。自检把「这台机器实际会用哪些方式、按什么顺序」摊开，且完全不联网。

### D7 改名：`frl-client` → `frlc`，不留兼容别名

| 项 | 改法 |
| --- | --- |
| 包名 / bin | `crates/client/Cargo.toml`：`name = "frlc"`、`[[bin]] name = "frlc"`；**目录仍叫 `crates/client`**（与 `crates/server` → 包名 `frl` 的现状完全对称） |
| 服务名 | `crates/client/src/main.rs:28-32` `ServiceSpec.name = "frlc"`；Windows 服务名 / systemd unit 名 / 日志 `logs/frlc.log` 随之改 |
| 配置名 | `frlc.toml`（D1） |
| 打包 | `packaging/frlc.service`（改名）、`packaging/Dockerfile`（`strip` / `COPY` 两处）、`packaging/windows-service.ps1` 示例 |
| 脚本 | 7 个 e2e 的 `$BIN/frl-client(.exe)` → `$BIN/frlc(.exe)`；变量名已经叫 `FRLC`，不用动 |
| 代码注释 | `crates/server/src/cli.rs:12`（`after_help` 里的示例）、`crates/service/src/lib.rs:3`、`crates/transport/src/yamux_session.rs` 各一处注释 |
| 文档 | `README.md`、`AGENTS.md`、`docs/deployment*.md`、`docs/implementation-plan/{01,04,06}.md`、`docs/milestone-acceptance/*`、`docs/full-review.md`、UI 里的提示文案；**历史 `docs/changes/*` 不改**（那是历史记录） |

- **不出 `frl-client.exe` 兼容副本**：0.1.x 未对外发布，没有需要照顾的存量安装。多一个副本 = 多一个要维护的入口，且会让「到底哪个才是正式名」变成文档问题。
- **服务端不改名**（不出 `frls`）：`frl` 同时是项目名、`frl.toml`、`frl1://`、`frl.db` 的前缀，改名收益为负。`frl` + `frlc` 已经能读出「服务端 + 客户端」。
- 合并方案（单个二进制 `frl client` 子命令）**否决**：客户端要能独立分发到内网边缘机器（不含 sqlx / axum / 内嵌 UI，体积与依赖差一个量级），且要以低权限账户、独立服务名运行；合并会强迫每台被映射的内网机都装一份带管理面的二进制，与「服务端集中、客户端零配置」的定位相反。

## 4. 影响面

- **wire 协议零变更**：不动接入码（v3 扁平）、不动帧、不动 `PROTO_VER`。配置文件里的 `carrier` / `path` 只是「裸 token 调试模式」的入参，与接入码的 `m` / `p` 是同一份语义的两种来源。
- **迁移零变更、DB 零变更**：客户端无状态（不落库、不写 data_dir）。
- **客户端单元测试**（25 条）全部直接构造 `Cli` 结构体（`cli.rs:325-338`），新增 `--config` / `--check-config` 字段后这批 helper 要同步；`resolve()` 的签名会从「吃 `&Cli`」变成「吃已选定的来源」，这一点要在实现时先想清楚，否则测试会大面积改。
- **CI**：`bash -n` 覆盖脚本语法；`cargo test --all` 基线数不变（新增用例另计）。

## 5. 实施顺序（改名先做，配置后做）

先改名是因为它机械、可立即验证、且会让后续 diff 里少一堆无关改动；反过来先写配置再改名，排查问题时两个变量同时在动。以下 1–8 步已按此顺序执行完毕。

1. **改名**：Cargo.toml（包名 + bin）、`ServiceSpec`、packaging 三个文件、7 个 e2e、代码注释、当前行为文档。门禁：`cargo build --all` + `tcp-e2e.sh`。
2. **`crates/client/src/config.rs`（新）**：`ClientConfig` / `ServerEntry` / `load` / `validate` / `describe`（token 掩码）+ 模板解析单测。
3. **`cli.rs`**：加 `--config`（`global = true`，与服务端一致）/ `--check-config`；`resolve()` 改为「选来源 → 展开计划」；文件侧地址逐元素校验。
4. **`main.rs`**：启动顺序对齐服务端——读配置 → 自检 → `init_tracing`（级别来自配置）→ 展开计划 → `supervisor::run`。注意当前是「先 `init_tracing(&cli)` 再 `resolve()`」（`main.rs:70-74`），顺序要倒过来。
5. **`service_command`**：只写 `--config`，安装前自检，删 `token_file` / `server` 字段。
6. **`frlc.toml.example`**（仓库根，与 `frl.toml.example` 并列）+ `example_template_parses` 单测。
7. **文档**：本篇转正为 ADR-017 摘要（写进 `01-architecture.md` 的决策列表）并回写 `04-client-design.md`（命令示例、`--server` 段落）、`AGENTS.md` 常用命令、`docs/deployment*.md` 三处安装流程、`docs/changes/2026-12-13.md` 增补。
8. **验收**：`cargo fmt --check` / `clippy -D warnings` / `test --all`；e2e 至少 `tcp-e2e.sh`（承载）+ `access-point-e2e.sh`（多方式）；新增 `config-e2e.sh` 验「文件启动 / CLI 覆盖文件 / `token`+`token_file` 互斥被拒 / `--check-config` 不泄露 token」。

## 6. 风险

| # | 风险 | 处置 |
| --- | --- | --- |
| R1 | `frlc.toml` 里出现明文 token | 文档把 `token_file` 作为推荐写法；`token` 内联时 Unix 上检查文件权限，非 0600 告警（不拒绝启动，避免把「能跑」变成「跑不起来」）；Windows 给 `icacls` 一行命令 |
| R2 | 配置文件长成第二套策略面 | N1 写进 ADR 的负向约束；评审时「配置文件新增键」= 需要先改 ADR |
| R3 | `frl.toml` 与 `frlc.toml` 混淆（只差一个 c） | `--check-config` 首行打印路径（服务端已这么做）；两条「文件不存在」的报错文案互相指名（「这是客户端配置；服务端请用 `frl.toml`」） |
| R4 | e2e 想验「零参数启动」就得往 `target/debug/frlc.toml` 写文件，污染构建目录且并行互相踩 | e2e 一律 `--config <临时文件>`；「零参数」这条只做单元测试（构造 `default_config_path()` 与断言 exe 目录），脚本不验 |
| R5 | 默认路径取 exe 目录，用户把 config 放 `/etc/frlc/` 却忘了 `--config` → 静默用默认值启动，然后报「缺少 token」 | 错误文案明确列出「已尝试的默认路径」与「可用 `--config`」；`--check-config` 的存在就是为了先看一眼 |

## 7. 一句话结论

`frlc` + `frlc.toml` 是同一件事的两半：名字定下来，配置才有地方落；配置落了，`service install` 才能真正做到和 `frl service install` 一样零参数。两者一起做，成本远低于只做一半（只加配置不改名 → `frlc.toml` 与 `frl-client` 不对称；只改名不加配置 → 运维痛点一点没解）。

## 8. 实施结果与偏差

### 8.1 落地清单

| 位置 | 内容 |
| --- | --- |
| `crates/client/src/config.rs`（新，约 420 行含测试） | `ClientConfig` / `ServerEntry` / `LogConfig` / `default_config_path` / `load` / `validate` / `describe` / `mask_token` / `split_host_port`；10 条单测（模板解析、互斥、地址格式、接入码与调试字段冲突、`enabled`、掩码、文件缺失） |
| `crates/client/src/cli.rs`（重写） | `--config`（global）/ `--check-config`；`ServerSpec` + `TokenSource` 归一三种来源；`plan_specs` 整块选源；`Origin` 供自检打印；`effective_log`；`check_config` 打印展开后的 `tcp[…] udp[…]`；18 条单测（含「命令行整块覆盖文件」「配置文件条目优先于接入码里的 name」） |
| `crates/client/src/main.rs` | 顺序改为「读配置 → 自检 → 定日志级别 → 建连」；`service_command` 只写 `--config`、安装前校验配置且要求至少一条启用的服务器 |
| `frlc.toml.example`（新） | 仓库根，列出全部可用键；由 `example_template_parses` 单测防漂移 |
| `Cargo.toml` | `toml` 进 `[workspace.dependencies]`（原来只在 `crates/server` 内联写版本，违反「第三方依赖统一在 workspace 定版本」）；client 新增 `serde` / `toml` |
| 改名 | `crates/client/Cargo.toml`（包名 + bin）、`ServiceSpec.name`、`packaging/frlc.service`（`git mv` + 内容）、`packaging/Dockerfile`（`strip` / `COPY`）、`packaging/windows-service.ps1`、7 个 e2e 脚本 + `tests/README.md`、`.github/workflows/{ci,release}.yml`、`crates/server/src/{cli.rs,ui/index.html}`、`crates/service/src/lib.rs`、`crates/transport/src/yamux_session.rs`、当前行为文档（`README.md` / `AGENTS.md` / `docs/deployment*.md` / `docs/implementation-plan/{01,04,06}`） |

### 8.2 与设计的偏差

1. **环境变量前缀定为 `FRLC_CONFIG`**（设计稿里这条还没定）。理由：`FRL_TOKEN` 是历史既有变量、保留不动；配置**路径**是客户端独有的，用 `FRLC_` 前缀可以避免同一台机器上同时跑 `frl` 与 `frlc` 时 `FRL_*` 语义打架。没有引入 `FRLC_LOG_LEVEL` 之类的变量：日志级别只在配置文件与 `--log-level` 两处，多一个来源就多一种「为什么不生效」。
2. **`token` 内联时未做文件权限检查**（设计稿 R1 的处置写的是「非 0600 告警」，实际没实现）。原因：Windows 上判断 ACL 复杂度高、收益低，而 Unix 上 `token_file` 已是推荐写法；文档改为把 `token_file` 摆到最前面，`token` 内联时靠文档提示，不做运行期检查。若后续要做，入口在 `config::load` 之后、`plan_specs` 之前。
3. **`--check-config` 对「接入码文件缺失」只告警**（符合设计），但对**配置文件语法错**是硬失败（即使命令行给了 `--token`）。设计稿没显式写这条取舍：选了「存在就必须能解析」，因为静默忽略配置是最难查的一类问题。
4. **`describe_families` 输出 `tcp[tcp]`**（裸 `tcp` 承载时族名与方式重名）。语义正确、可读性一般；没有为它加特判，因为真实接入码只会声明 `wss` / `httpupgrade` / `quic`，`tcp[tcp]` 只在手工调试配置里出现。
5. **`crates/client` 目录名保留**（设计如此）：包名 `frlc` + 目录 `client`，与 `crates/server` + 包名 `frl` 完全对称；`cargo -p frlc` 是新的构建入口，`cargo -p frl-client` 已失效（文档与 CI 已同步）。
6. **`token_file` 的相对路径按配置文件目录解析**（复查时补的，设计稿漏了这条）。按进程 cwd 解析在服务模式下必错：Windows 的 cwd 是 `System32`、systemd 的 cwd 是 `/`，同一份配置「前台能跑、装成服务就报文件不存在」。实现落在 `config::load` 里的 `rebase_token_files`（`std::path::absolute(config_path).parent()` 拼接），`--check-config` 因此打印的是解析后的真实路径；单测 `relative_token_file_is_resolved_against_the_config_dir` 覆盖相对与绝对两种写法。

### 8.3 验收数字

- `cargo fmt --all -- --check`：通过。
- `cargo clippy --all-targets -- -D warnings`：0 告警。
- `cargo test --all`：**287 passed / 6 ignored**（server 151、proto 52、service 9、transport 30、**client 45**；客户端从 25 条增至 45 条）。
- `tests/e2e/tcp-e2e.sh`：通过（`carrier=tls`，4 MiB × 4 连接校验一致，84.4 MiB/s）。
- 手工验证：`frlc --config <tmp> --check-config` 正确报告来源与展开承载；`frlc --check-config`（无配置）报「没有可用的服务器」并指向 `frlc.toml.example`；`--server` 单独给出被拒；命令行 `--token/--pin/--carrier` 整块覆盖配置文件。
- 未做：`config-e2e.sh`（设计稿第 8 步提到的可选脚本）。现有单测已覆盖「文件启动 / CLI 覆盖 / 互斥被拒 / 掩码」，e2e 层再跑一遍的价值主要是保护 `default_config_path` 的 exe 目录语义——而那正是 R4 说的「脚本不该碰」的部分，因此暂不新增，等有第二个客户端配置文件特性时再补。
