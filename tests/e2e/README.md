# tests/e2e

可重复执行的端到端冒烟。脚本只依赖已编译的 `target/debug/{frl,frlc}`、`curl` 与 `python`，跑完自清理。
建客户端与建隧道由 `lib/admin.sh` 走管理面 REST（CLI 已无 `client add` / `tunnel add`），
所以脚本顺序固定为「起服务端 → 登录 → 建资源 → 起客户端」。

## 脚本

| 脚本 | 覆盖 |
| --- | --- |
| `tcp-e2e.sh` | 单承载接入（默认 `tls`）→ 单条 TCP 隧道 → `bench` 4 MiB × 4 连接字节校验 → 带 Bearer 的 `/v1/healthz`、`/v1/metrics`、`/v1/readyz` 状态码与旧免鉴权端点已移除（404）、`/v1/metrics` 无令牌 / 仅 Cookie 均 401 → `GET /` 状态码 → 未登录 `/api/overview` 必须 401 |
| `access-point-e2e.sh` | **一个端口**（同一接入点 `:PORT`，TCP + UDP 双 socket）上按连接内容协商 `tls` / `wss` / `httpupgrade`、UDP 面 `quic`（ADR-014/015），四种承载各跑一轮数据面校验；未启用的 `ws` 必须被拒且不建会话；接着用接入码接入验证 **tcp + udp 两条会话并行**（`sessions=2`、`clients=1`）、`data_plane` 非法值 422 与 `round_robin` 热生效；强杀后两条会话都要按空闲超时回收；最后验 **接入点热重建**（改端口 → 旧端口停、新端口起、数据面通、进程 PID 不变） |
| `sni-e2e.sh` | SNI 分流（不终结 TLS）与 ACL / 健康检查：同端口按域名路由到各自隧道、未匹配或非 ClientHello 连接被丢弃、`allow_cidrs` 对 TCP / SNI / UDP 三类隧道均生效、目标不可达后健康状态转 `down` 并快速拒绝 |
| `geo-e2e.sh` | 数据面国家黑白名单：allow / deny 判定、UDP 逐包判定、指标、库缺失与损坏的失败语义 |
| `config-e2e.sh` | 配置快照与回滚：变更即落快照、重复对齐不落、回滚精确恢复、管理员口令不参与回滚 |
| `admin-tls-e2e.sh` | 管理面自签 TLS：只监听 HTTPS、Cookie 带 `Secure`、启动日志指纹与证书一致 |
| `admin-path-e2e.sh` | 随机入口路径：前缀外直接断连（零字节）、前缀内语义不变、Cookie `Path` 收窄、重启后前缀稳定 |
| `local-e2e.sh` | 本机归属隧道（「服务端自身」）：内置 `kind='local'` 行自动补齐且拒绝删除；TCP / UDP / 不可达三条隧道**不启动任何 `frlc`** 即 `running`；`bench` 4 MiB × 2 与 `udp-bench` 2×40 校验；目标不可达连续两次后 `health=down` 并快速拒绝 |
| `guard-e2e.sh` | 三类防护闸门：隧道 `rate_kbps=256` 下 1 MiB 耗时 ≥ 2s 且慢于不限速隧道、`frl_bytes_*` 增量正确；fail2ban `fail_threshold=1` 时错 token 首次即封禁、封禁期内正确客户端连不上（`blocked_conns_total` 增长）、8s 后自动恢复；单客户端 `allowed_kinds=["udp"]` 后新建 tcp 隧道 422、已有 tcp 隧道数据流被客户端拒绝、udp 隧道 `udp-bench` 通过 |
| `recovery-e2e.sh` | 灾备闭环：运行中 `db backup`（不停服）→ `db check` 备份 → 无 `--force` 恢复被拒 → 删 `frl.db` → `restore --force` → 重启后客户端 / 隧道 / 设置 / 接入点全回来、原接入码可用且 `bench` 校验一致；`config export` / `--dry-run` / `import` 按名字 upsert 且不删新增客户端；非 SQLite 文件 `db check` 必须失败 |
| `schedule-e2e.sh` | 隧道定时开关（17 册）：秒级 `off`/`on` 规则到点改 `enabled`/`state` 且客户端隧道表随配置同步 0↔1，恢复后 `bench` 校验一致；人工停用被下一次 `on` 覆盖且审计出现 `scheduler:<id>`；全局暂停时到期规则只滚动 `next_run_at`、跨周期不执行，恢复后错过的不补、下一个到点照常触发；停机期间到期的规则重启后不执行且 `next_run_at` 重算到未来；`frl schedule` CLI 增删改查 / `run` / `pause` / `resume` 走同一份 store 校验（审计 `actor=cli`、重复规则被拒）；删除隧道规则级联清空，`config export` 不含规则（D4） |
| `upgrade-e2e.sh` | 版本升级演练（P0-2）：建库（客户端 / 接入码 / 隧道 / 设置 / 定时规则）→ 停服把库退回 0005（模拟 0.1.14 发布库：删 `api_tokens` / `command_logs` 与迁移记录 6、7）→ 当前二进制启动自动迁移 0006 + 0007，数据 / 设置 / 规则保留、原接入码可重新接入且 `bench` 校验一致、`api_tokens` 可新建列出且 `command_logs` 可写可读；伪造未来迁移 9999 时打开库必须被拒绝并给出可达版本信息 |
| `ipv6-e2e.sh` | IPv6 双栈监听（F3）：接入点 `[::]:PORT` 下客户端经 `[::1]` 接入（wss）；同一条 TCP 隧道在 `[::1]` 与 `127.0.0.1` 上都 `bench` 校验一致（双栈端口）；公网经 IPv4 进入、客户端转发到 `[::1]` 内网目标校验一致 |
| `command-e2e.sh` | 命令通道（14 册）：`commands_enabled` 默认关 422 → 开启热生效与 `command_ready`；加密会话 + `command.v1` 下发 argv 直接 exec：ok（stdout/stderr/退出码/字节数）、failed 非零码、rejected（`not_allowed` / `unknown_builtin`）、空 argv 400、40 KB 输出截断 `omitted_bytes` 精确、超时 `timeout` 保留已输出；并发 `busy` 409、策略 `commands_disabled` 422、`@restart` 先 ok 后重连、`@reboot` 非 root `permission_denied`、历史列表与审计落库、会话断开在途 `lost`、客户端未开启 `rejected{disabled}`、明文 ws `no_secure_session` |

以上脚本全部接入 `.github/workflows/e2e.yml`，且每个脚本独占一个 job（一个失败不跳过其余）：

- **PR**：`tcp-e2e.sh`（仅 `tls`）+ `sni-e2e.sh` + 管理面 UI 冒烟（`tests/ui`，Playwright）；只改文档等无关文件时由 `paths` 过滤跳过。
- **每日 UTC 18:00**：`tcp-e2e.sh` 跑 `tls` / `wss` / `httpupgrade` / `quic` 四种承载，十三个专项脚本全跑。
- **手动**：可指定六种承载之一与并发数，专项脚本全跑。
- **Windows 最小集**（`windows-latest`，三种触发都跑）：固定跑 `tcp-e2e.sh`（默认 `tls`）与 `access-point-e2e.sh`，作业内统一 `shell: bash`（Git Bash），覆盖 Windows 专属路径；不铺全量矩阵。

```bash
cargo build --all                     # 脚本用 debug 构建
tests/e2e/tcp-e2e.sh                  # 默认 tls，端口 18024/18080/10011/19011
tests/e2e/access-point-e2e.sh         # 单端口多承载，端口 18443/18447/18480/10021/19021
tests/e2e/sni-e2e.sh                  # SNI 分流 + ACL + 健康检查，端口 18081/18443-18445/10012-10016/19012-19013
tests/e2e/geo-e2e.sh                  # 国家黑白名单
tests/e2e/config-e2e.sh               # 配置快照与回滚
tests/e2e/admin-tls-e2e.sh            # 管理面自签 TLS
tests/e2e/admin-path-e2e.sh           # 管理面随机入口路径
tests/e2e/local-e2e.sh                # 本机归属隧道（服务端自身，无客户端），端口 18481/10022-10024/19022-19023
tests/e2e/guard-e2e.sh                # 限速 / fail2ban / 客户端策略，端口 18085/18035/10035-10038/19035-19036
tests/e2e/recovery-e2e.sh             # 备份恢复 + 配置导入导出，端口 18086/18036/10039/19039
tests/e2e/schedule-e2e.sh             # 隧道定时开关（cron 规则 / 暂停恢复 / CLI），端口 18088/18038/10040/19040
tests/e2e/upgrade-e2e.sh              # 版本升级演练（0005 库自动迁移 0006+0007 / 未来版本库拒绝），端口 18089/18039/10041/19041
tests/e2e/ipv6-e2e.sh                 # IPv6 双栈监听（接入点/隧道端口双栈 + IPv6 目标），端口 18090/18031/10042-10043/19042-19043
tests/e2e/command-e2e.sh              # 命令通道（开关/执行终态/截断/超时/内置/策略/会话断开/审计），端口 18092/18450
(cd tests/ui && npx playwright test)   # 管理面 UI 冒烟（先 npm ci + 安装 Chromium），端口 18088
CARRIER=wss tests/e2e/tcp-e2e.sh      # 换承载：tls | tcp | ws | wss | httpupgrade | quic
CARRIER=httpupgrade KEEP=1 tests/e2e/tcp-e2e.sh   # 保留现场（临时库与日志）
BYTES=67108864 CONNS=8 tests/e2e/tcp-e2e.sh       # 加压
```

端口默认值：`tls 18024`、`tcp 18025`、`wss 18026`、`quic 18027`、`httpupgrade 18028`、`ws 18029`；管理面 `18080`；隧道 `10011`；echo `19011`。接入点为测试端口会把默认接入点挪过去（同端口号 TCP/UDP 可共存）。

> `CARRIER=ws|tcp` 时脚本会自动在 `frl.toml` 打开 `allow_plaintext_token`：明文承载默认拒绝携带 token（ADR-012），不打开就永远验不到它们。都可用 `PORT_*` 环境变量覆盖，避开本机已占端口。

## 约定

1. **端口**：一律 18xxx / 100xx / 19xxx，不碰生产默认的 8080 与 8024–8029。
2. **自清理**：退出时杀进程、删临时目录；失败时保留目录并打印各日志末 20 行，退出码非 0。
3. **可判定**：每步都是断言（HTTP 状态码 / `校验一致` 字样），不靠人工看日志。
4. **产物**：`tests/e2e/out/run-<pid>/`（含 `frl.toml`、`data/`、`logs/`），已 gitignore，不入库。

## 已知边界

- 脚本覆盖 `tcp` 隧道；UDP 映射的专项吞吐仍用 `frl udp-bench` 手工测（见 `docs/milestone-acceptance/02-m3-m5.md`），`quic` 数据面已由 `access-point-e2e.sh` 覆盖。
- 登录 / CSRF 链路已由 `lib/admin.sh` 覆盖（未登录 401 由 `tcp-e2e.sh` 断言）；策略闸门的组合仍在手工验收（`docs/milestone-acceptance/03-m6-m7.md`）。
- Windows 下没有 SIGTERM 语义，优雅退出只能验 Ctrl-C 或到 Linux 上跑。
- Git Bash（MSYS）会把传给原生 exe 的 `/...` 参数改写成 Windows 路径：`frlc` 的 `--path /ws/<hex>` 必须用 `MSYS2_ARG_CONV_EXCL="*"` **局部**禁用转换（不能全局 export，否则 `curl -o /dev/null`、`-b <路径>` 会失效）。`tcp-e2e.sh` / `access-point-e2e.sh` 已按此处理。
- `command-e2e.sh` 可在 Git Bash（MSYS/MINGW）下直接跑：`@restart` 在 Windows 是「起新进程后旧进程退出」（Unix `exec` 保留 PID），脚本用 `--config "$RUN/..."` 让命令行带上运行目录，重启后用 PowerShell 按运行目录定位新 `frlc.exe` 并用 `taskkill` 终止，`cleanup` 也按运行目录兜底；`@reboot` 断言在 Windows 跳过（避免真重启），由 Linux CI 覆盖。
- `access-point-e2e.sh` / `guard-e2e.sh` / `recovery-e2e.sh` 的收尾断言要等 **QUIC 空闲超时（20s）**：客户端被强杀时没有 `CONNECTION_CLOSE`，服务端只能靠「多久没收到包」判定，所以这几个脚本比 `tcp-e2e.sh` 慢 20–40s。
- 在线判定一律用 `frl_clients_online`（按客户端去重），不要用 `frl_sessions_online`：同一客户端会并行持有 tcp 族与 udp 族两条会话（ADR-014），等「会话 = 1」会永久不满足或只撞上几毫秒的窗口。
- 「在线」≠「配置已生效」：服务端会话注册完还会异步下发配置，客户端没落地前会把数据流关掉（`未知隧道（配置可能尚未同步）`）。任何 `bench` / `udp-bench` / 分流计数之前都要先 `wait_client_tunnels <client.log> <最少条数>`，否则偶发 `Broken pipe`。
