# 部署手册（简化版）

面向**单机自托管**的最小可用部署：一台有公网 IP 的服务器跑服务端，若干内网机器跑客户端。  
不覆盖高可用、多节点、集群调度——那需要外部负载均衡与会话粘滞，不在当前范围。

全流程约 10 分钟。只想知道命令的看第 1 节，想知道为什么的看后面。

> **Windows 请看 [`deployment-windows.md`](deployment-windows.md)。** 本文命令全部是 Linux 的
> （systemd / `/etc` / `ufw`），在 Windows 上一条都不能直接照抄——路径、防火墙、服务注册
> 三处完全不同；协议、配置、DB 一致。

> **命令约定**：第 1 节给的是可直接复制的完整命令（都带 `--config /etc/frl/frl.toml`）；  
> 后面各节为了简洁省略了这个参数。**实际执行时别省**——`--config` 默认值是相对路径  
> `frl.toml`，与 systemd unit 用的 `/etc/frl/frl.toml` 不是一个文件，省了就会读到空配置。



---

## 0. 先选对包（gnu / musl）

发版页有 3 份压缩包（Linux 两份 + Windows 一份；macOS 构建暂时关闭）。Linux 两份的区别只在「二进制链接哪套 C 运行时」：

| 产物 | 链接方式 | 适用 |
| --- | --- | --- |
| `frl-<版本>-x86_64-unknown-linux-gnu.tar.gz` | 动态链接宿主 **glibc** | 现代发行版（Debian 13 / Ubuntu 24.04 / RHEL 9 及以上）。体积最小、运行最快 |
| `frl-<版本>-x86_64-unknown-linux-musl.tar.gz` | **全静态**（自带 musl libc，不用宿主任何 .so） | 任意 x86_64 Linux：CentOS 7（glibc 2.17）、Debian 11/12、Ubuntu 20.04/22.04、Alpine、容器基础镜像 |

判断依据是宿主 glibc 版本（`ldd --version` 第一行）。gnu 包在 `ubuntu-latest`（当前 glibc 2.39）上构建，目标机低于该版本直接报 `GLIBC_2.39 not found`——这不是缺依赖，是包选错了。
**拿不准就用 musl 包。**

musl 包的两点差异，选之前先确认能接受：

- **DNS 走 musl 内置解析器**：只读 `/etc/resolv.conf` 与 `/etc/hosts`，不加载 `nsswitch.conf`
  里的模块——`nss-mdns`（`.local`）、LDAP / sssd、自定义 NSS 插件都不生效。
  客户端 `--server` 填域名正常可解析；内网若靠 mDNS 或 sssd 找服务端，就改用 gnu 包。
- 静态二进制体积大 2–3 MB，且 `LD_PRELOAD` 之类注入对它无效。

本文下面所有命令对两份包**完全一样**（都假定已解压到当前目录）。

---

## 1. 一分钟版

```bash
# 服务端（以 root 执行安装，之后所有 frl 命令都用 frl 账户跑）
install -m755 frl /usr/local/bin/frl
useradd --system --home /var/lib/frl --shell /usr/sbin/nologin frl 2>/dev/null || true
install -d /var/lib/frl /etc/frl
# 发行包自带国家库；不用国家名单可跳过这两行
install -d -o frl -g frl /var/lib/frl/geoip
install -m644 data/geoip/* /var/lib/frl/geoip/
chown -R frl:frl /var/lib/frl /etc/frl

cat > /etc/frl/frl.toml <<'EOF'
data_dir = "/var/lib/frl"

[admin]
bind = "127.0.0.1:8080"
# 入口前缀：默认 auto = 首启生成随机前缀，完整 URL 看启动日志 entry= 或 frl admin path；
# 想固定根路径就显式写 "/"
path = "auto"

[security]
allow_insecure = false
allow_plaintext_token = false

[log]
level = "info"
EOF
chown frl:frl /etc/frl/frl.toml

sudo -u frl frl --config /etc/frl/frl.toml --check-config       # 自检，不启动
sudo -u frl frl --config /etc/frl/frl.toml admin set-password   # 必须先设，否则管理面无法登录
# 注册为系统服务：首次安装默认 auto（写 unit + daemon-reload + enable）；
# 重复安装不写 --start-type 时保持当前 enable 状态
frl --config /etc/frl/frl.toml service install
systemctl start frl
frl service status                                 # 状态 + 启动类型

# 开放接入点（同一个端口号的 TCP 与 UDP 都要放）
ufw allow 8024/tcp && ufw allow 8024/udp
ufw allow 10000:20000/tcp                          # 隧道端口段，按需收窄

# 取管理面入口路径（默认随机前缀；下面用它登录）
sudo -u frl frl --config /etc/frl/frl.toml admin path
```

> `frl service install` 生成的 unit 与 `packaging/frl.service` 等价（`Type=simple`、
> `Restart=always`、`KillSignal=SIGTERM`、`WorkingDirectory` 指向 exe 所在目录），
> 但不含 `User=frl` / `StateDirectory`：它按**当前用户**（一般用 root 执行）注册，
> 需要专用账户时改 `/etc/systemd/system/frl.service` 后 `systemctl daemon-reload`。
>
> 这里必须显式写 `--config`：省略时默认读**可执行文件所在目录**的 `frl.toml`
> （即 `/usr/local/bin/frl.toml`），而配置放在 `/etc/frl/frl.toml`。

然后打开管理面，在「客户端 → 新建」拿接入码（只显示一次），在「隧道 → 新建」建映射（内网 `127.0.0.1:22` → 服务端端口，公网端口留空则自动分配）。建客户端与建隧道只在管理面，
CLI 不再提供 `client add` / `tunnel add`：策略闸门与审计都只在管理面这一条路径上。

> **CLI 一定要用 `frl` 账户跑。** 这些子命令直接写 SQLite；用 root 跑会生成 `root:root` 的  
> `frl.db`，之后 systemd 里的 `frl` 用户打不开，表现为「启动即报数据库错误」，而错误信息不会  
> 提权限。已经踩了用 `chown -R frl:frl /var/lib/frl` 补救。

客户端机器上：

```bash
install -m755 frlc /usr/local/bin/frlc
useradd --system --home /nonexistent --shell /usr/sbin/nologin frlc 2>/dev/null || true
install -d -o frlc -g frlc -m 750 /etc/frlc
install -m 600 -o frlc -g frlc /dev/null /etc/frlc/client.token
echo 'frl1://…' > /etc/frlc/client.token      # 粘贴上面拿到的接入码，属主不变
install -m 640 -o root -g frlc frlc.toml.example /etc/frlc/frlc.toml
$EDITOR /etc/frlc/frlc.toml                   # token_file 指向上面那个文件，addresses 填可达地址
frlc --config /etc/frlc/frlc.toml --check-config   # 先自检：读的是哪个文件、展开成哪些承载
frlc service install --config /etc/frlc/frlc.toml  # 服务参数只有 --config
systemctl start frlc
frlc service status
```

`/etc/frlc/frlc.toml` 的最小内容（多台服务器就多写几个 `[[server]]` 块）：

```toml
[[server]]
name = "prod"
token_file = "/etc/frlc/client.token"
addresses = ["203.0.113.5:8024", "203.0.113.5:8443"]   # 有序故障切换：只用第一个，坏了才切下一个
```

> `addresses` 写客户端实际可达的地址（NAT 后写公网 IP:端口）。每个元素必须是完整
> `host:port`；配置文件里没有「只写端口复用前一个 host」的简写（那是命令行的省字写法）。
> 需要专用账户时改用 `packaging/frlc.service` 手工装（它带 `User=frlc`），
> 并 `systemctl daemon-reload` 后启用；那份 unit 的 `ExecStart` 同样是 `--config`。

> **token 文件的属主必须是 `frlc` 本身**（`-o frlc -g frlc` + `600`）。  
> 用 root 建一个 600 的文件，service 以 `frlc` 身份运行时读不到，日志报  
> 「读取接入码文件失败: Permission denied」，而 unit 看起来完全正常。
> `frlc.toml` 本身不含凭据，640 `root:frlc` 即可；只有把 token 内联进配置时才需要把
> 配置本身也收紧到 600。

> **改地址不用重装服务**：编辑 `frlc.toml` 后 `systemctl restart frlc` 即可。这正是
> 从「`service install --token-file … --server …`」改成配置文件的原因——旧的安装方式
> 把地址焊在 unit 里，改一个端口要改 unit 文件。

看到隧道从 `stopped` 变 `running`，访问 `服务器IP:10000` 就等于访问客户端的 `127.0.0.1:22`。

---

## 2. 端口清单（必须先想清楚）

| 端口            | 用途                                                                              | 默认监听        | 谁能访问            |
| ------------- | ------------------------------------------------------------------------------- | ----------- | --------------- |
| `8024/tcp`    | **接入点 `default`**（TCP 面：默认勾选 `tls` / `wss` / `httpupgrade`，同一端口按握手内容区分；`ws` / `tcp` 需显式勾选） | `0.0.0.0`   | 公网，客户端来连        |
| `8024/udp`    | **同一个接入点的 UDP 面**（`quic`，与 TCP 同端口号，ADR-015：勾了 `quic` 就自动多绑一个 UDP socket）         | `0.0.0.0`   | 公网，客户端来连        |
| `10000–20000` | 隧道对外端口（自动分配区间）                                                                  | 按隧道定义临时绑    | 公网，**最终用户**来连   |
| `8080`        | 管理面 REST + UI                                                                   | `127.0.0.1` | 只本机（靠 SSH 隧道访问） |

ADR-014 把端口归到接入点，ADR-015 把方式勾选也挂到接入点上。默认播种**一个**接入点  
`default`（`0.0.0.0:8024`，同时勾 `tls` + `wss` + `httpupgrade` + `quic`），由 `bridge_endpoints`  
表持有，只在表为空时播种。所以：

- 不需要为 `wss`、`httpupgrade`、`quic` 各开一个端口——TCP 三种方式在 8024 上按握手内容区分，`quic` 用同端口号的 UDP。
- 防火墙记得同时放行 8024 的 TCP **和** UDP；只放行 UDP 时只有 `quic` 可用，只放行 TCP 时客户端走 TCP 面。
- 新增接入点（比如换端口绕封）用 `frl endpoint add --name ap2 --listen 0.0.0.0:8443 --methods tls,wss,quic`，  
  然后**点管理面的「重载监听」或 `POST /api/endpoints/reload`**，不用重启。
- `quic` 建议保持勾选：它是客户端并行的第二条路，TCP 被限速/丢包时它是唯一退路。

---

## 3. 服务端细节

### 3.1 `frl.toml` 能写什么

只接受这四组键（多写一个键直接启动失败，`deny_unknown_fields` 是刻意的）。完整的带注释模板（全部可用键与默认值）在仓库根 `frl.toml.example`，`cp` 成 `frl.toml` 后改 `data_dir` 即可：

| 键                                                        | 说明                                                                  |
| -------------------------------------------------------- | ------------------------------------------------------------------- |
| `data_dir`                                               | 数据目录：`frl.db`、`tls/`、`backups/`，以及按需出现的 `admin_tls/` 与 `admin.path` |
| `[admin] bind` / `tls` / `tls_cert` / `tls_key` / `path` | 怎么到达管理面（bootstrap 层，不能放 DB）                                         |
| `[security] allow_insecure` / `allow_plaintext_token`    | 弱化开关，只能 TOML 打开                                                     |
| `[log] level` / `format`                                 | 日志                                                                  |

其余（接入点与方式勾选、端口区间 10000–20000、保留端口、策略、限额、日志保留期与行数上限、流量聚合保留期、数据面选路）**全在 DB**，由 UI / CLI 修改后热生效。这是「DB 是唯一真相」的落地，不是遗漏。

容器化时可以用环境变量覆盖，免去改文件：`FRL_DATA_DIR`、`FRL_ADMIN_BIND`、`FRL_LOG_LEVEL`、  
`FRL_LOG_FORMAT`、`FRL_ALLOW_PLAINTEXT_TOKEN`。

### 3.2 首次启动会做什么

1. 建库并跑迁移（迁移**编译期内嵌**，二进制换了就自动升级 schema）。
2. `data_dir/tls/` 下生成自签证书（ECDSA P-256，有效期到 4096 年）。**这个证书决定了接入码里的 `pin`**。
3. 播种默认接入点 `default`：`0.0.0.0:8024`，同时勾 `tls` + `wss` + `httpupgrade` + `quic`（TCP 与 UDP 同端口号，仅当表为空），并生成随机握手路径。
4. 校验数据库完整性，损坏则**拒绝启动**（从 `data_dir/backups/` 恢复）。

首次部署时先跑一次 `admin set-password`；没设口令时管理面拒绝登录。它直接写库，所以服务端在跑也能设，但**已登录的会话仍然有效**，要强制下线得重启。

### 3.3 管理面怎么进去

默认只监听 loopback、不启用 TLS，这是安全默认值，别改。三种进入方式：

**A. SSH 隧道（推荐，零配置）**

```bash
ssh -N -L 8080:127.0.0.1:8080 user@服务器
# 浏览器打开启动日志里的 entry（形如 http://127.0.0.1:8080/<前缀>/）
# 忘了前缀：sudo -u frl frl --config /etc/frl/frl.toml admin path
```

**B. 反代 + 真证书**：nginx/Caddy 挂域名与证书，后端指 `127.0.0.1:8080`。  
管理面自己不必开 TLS。

**C. 管理面直连公网**（只在前面没有反代时）

```toml
[admin]
bind = "0.0.0.0:8443"
tls = true
tls_cert = "/etc/letsencrypt/live/ferriline.example.com/fullchain.pem"
tls_key = "/etc/letsencrypt/live/ferriline.example.com/privkey.pem"
```

开了 `tls = true` 就**不再监听明文**（不做 80→443 跳转）。自签会在浏览器报警，  
所以直连公网时应当配真证书。

**入口路径**：`[admin] path` 默认 `"auto"`，首启生成 22 字符随机前缀（落在 `data_dir/admin.path`），
扫不到也就猜不到；前缀之外的请求**直接断连、不回任何字节**（不是 404，404 仍等于承认这里有服务），所以探针漏配前缀时看到的是空回复而不是 404。启动日志的 `entry=` 与 `frl admin path` 都能取回，
`frl admin path --reset` 重来。要从根路径访问就显式写 `path = "/"`——那等于放弃这层加固，别在公网部署上这么做。

**对外接口与 API 令牌**：Web 管理端只走 Cookie 会话；脚本 / 监控调 `<前缀>/v1/*` 只认
`Authorization: Bearer frl_api_...`，与管理端登录**完全独立**。接口只用 `GET`（读）与
`POST`（修改/动作），scope 按实体分类、严格独立不隐含：`health:read`（`/v1/healthz`、`/v1/readyz`）、
`metrics:read`（`/v1/metrics`）、`tunnels:read` / `tunnels:write`（隧道列表/详情/来源名单、
启停与来源名单覆盖）、`logs:read`（`/v1/logs/connections`）、`audit:read`（`/v1/audit`）、
`security:read` / `security:write`（`/v1/security/countries`）。令牌在管理面「API 令牌」页或本机
`frl api-token create --name <名称> --scope health:read --scope metrics:read` 创建
（默认 90 天，`--expires-days 0` 长期有效），明文只显示一次、库里只存 SHA-256，吊销立即生效。
`tunnels:write` / `security:write` 可改来源名单（全局国家名单可影响全部公网连接），请按最小权限授予。
旧的免鉴权 `<前缀>/healthz`、`<前缀>/readyz`、`<前缀>/metrics` 已移除（前缀内 404）。
Bearer 按明文传输（不强制 HTTPS），公网直连时按链路风险决定是否加反代 / TLS；
`frl admin path --hint docker|k8s|prometheus` 会给出带 Bearer 的探针与抓取片段。

---

## 4. 客户端

### 4.1 接入码怎么给

管理面「客户端 → 新建」会输出一条 `frl1://…`，**只显示一次**（CLI 不再提供 `client add`）。  
它内含 token（身份）、pin（服务端公钥指纹）、握手路径与允许方式，**不含地址**；客户端在 `frlc.toml` 的 `addresses`（或命令行 `--server`）里给出实际可达的 `ip:端口`（接入码绑定一台服务器，多台服务器各一条码、各一个 `[[server]]` 块）。它与 token 等同凭据：

- 走加密 IM / 密码管理器传递，别贴群里、别进工单。
- 丢了在管理面「客户端 → 重发接入码」（`POST /api/clients/{id}/enroll`，token 不变）；  
  怀疑泄露就用「轮换 token」（`POST /api/clients/{id}/token`，换 token 并踢下线）。  
  CLI 只保留 `client list`，登记、发码与重发都必须走管理面。
- 换服务端证书后**所有旧接入码失效**，必须重发（pin 变了）。

### 4.2 别把 token 写进命令行

`--token` 会出现在 `/proc/<pid>/cmdline` 与 shell history。写进 `frlc.toml` 的 `token_file`（指向一个 0600 文件）即可，`frlc.service` 已经按这个方式写好：

```toml
# /etc/frlc/frlc.toml
[[server]]
token_file = "/etc/frlc/client.token"
addresses = ["1.2.3.4:8024"]
```

文件属性两件事都要对：token 文件 `600` **且**属主是 `frlc`；`frlc.toml` 本身不含凭据，
640 `root:frlc` 就够（把 token 内联进配置时才需要连配置文件一起收紧到 600）。
临时排查也可以继续用命令行：`frlc --token-file /etc/frlc/client.token --server 1.2.3.4:8024`。

### 4.3 Windows

完整步骤见 **[Windows 部署](deployment-windows.md)**（服务端 + 客户端，含防火墙、服务注册、排障）。这里只提示三条最容易踩的：

- **别手工 `sc.exe create` 挂服务**——会报 1053 并杀掉进程。用内置的
  `frl service install` / `frlc service install`（进程内 service dispatcher）；
  只有需要外部 stdout 轮转或旧版本二进制没有 `--run-as-service` 时，才用
  `packaging/windows-service.ps1`（NSSM 兜底）。
- **`--config` 与 `data_dir` 必须给绝对路径**——服务的当前目录是 `C:\Windows\System32`，
  相对路径会在那儿建库，不报错但找不回来。
- **防火墙要手工放行**——SYSTEM 身份运行没有「是否允许访问网络」弹窗，`8024/tcp`、`8024/udp`、
  隧道端口段全部要建入站规则。

```powershell
# 连接信息在 C:\frlc\frlc.toml（token_file 指向 client.token），服务参数只留 --config
.\frlc.exe --config C:\frlc\frlc.toml --check-config
.\frlc.exe service install --config C:\frlc\frlc.toml
# NSSM 兜底（可选）：
.\packaging\windows-service.ps1 -Action install -Name frlc `
  -Exe 'C:\frlc\frlc.exe' -Args '--config C:\frlc\frlc.toml'
```

token 文件只授管理员与 `SYSTEM`（`icacls C:\frlc\client.token /inheritance:r /grant:r "SYSTEM:(R)" "Administrators:(F)"`）。`frlc.toml` 里没有凭据（`token_file` 指向上面那个文件），不需要同样的 ACL 收紧。

---

### 4.4 不装客户端：把服务端本机的服务映射出去

管理面「隧道 → 新建」的客户端下拉里有「**服务端自身（本机转发）**」。选它之后目标由
**服务端进程自己连**（`127.0.0.1`、本机网段或服务端能到的任何地址都行），不经过任何
`frlc`——所以这类隧道在**没有任何客户端在线**时也能跑。

- 适用：服务端机器上还跑着 nginx / 数据库 / 别的内网服务，只想开一个公网端口给它。
- 只有服务端侧策略生效：来源 ACL、国家黑白名单、限速、accept 速率照常；
  **客户端策略里的 `target_allowlist` 对它不适用**——它能连的地址就是服务端进程能连的地址。
- 目标填 `127.0.0.1:<管理面端口>` 等于把默认只听回环的管理面直接放到公网；这类隧道只让可信管理员建。
- 这条内置归属不能删、不能轮换接入码、也不计入「客户端」数量；要停就停它名下的隧道。

## 5. 容器

```bash
docker build -f packaging/Dockerfile -t frl:0.1.0 .

cat > /srv/frl/frl.toml <<'EOF'
data_dir = "/var/lib/frl"
[admin]
bind = "127.0.0.1:8080"
# 默认 auto：前缀落在卷里的 /var/lib/frl/admin.path，`docker exec frl frl admin path` 取回
path = "auto"
EOF

docker run -d --name frl --restart=always \
  -v /srv/frl/frl.toml:/etc/frl/frl.toml:ro \
  -v frl-data:/var/lib/frl \
  -p 8024:8024/tcp -p 8024:8024/udp \
  -p 10000-10100:10000-10100 \
  frl:0.1.0
```

三个坑：

- 镜像的 `ENTRYPOINT` 固定读 `/etc/frl/frl.toml`，**文件不存在会退回默认配置**（`data_dir=./data`，  
  在容器里等于 `/var/lib/frl/data`）。数据仍在卷内、不会立刻丢，但路径和文档/备份脚本的假设不一致，  
  迁移或异地备份时最容易漏掉它。必须有这个文件并写 `data_dir = "/var/lib/frl"`。
- 隧道端口段必须显式 `-p`，否则服务端在自己网络命名空间里绑了端口，宿主机访问不到。
- 管理面默认 loopback，要远程访问用 `-p 127.0.0.1:8080:8080` 再走 SSH 隧道，别 `-p 8080:8080`。

---

## 6. 日常运维

下面所有 `frl` 命令同样用服务账户执行（`sudo -u frl frl --config /etc/frl/frl.toml …`），  
理由同第 1 节：它们会写 `data_dir`，用 root 跑出来的文件 systemd 里的 `frl` 用户用不了。

### 备份

```bash
frl db backup                                  # VACUUM INTO，不需停服，输出到 data_dir/backups
frl db check                                   # 完整性 + schema 版本
```

服务端每天自动备份一次、保留 7 份，但**异地备份要自己做**（`backups/` 在同一块盘上，  
盘挂了备份也挂）。

数据库体积由三部分决定：连接日志（`log_retention_days` / `log_max_rows`）、流量聚合的  
分钟层（`traffic_minute_days`）与小时层（`traffic_hour_days`）。日层按设计**不自动清理**，  
按需手动维护（操作会写审计）：

```bash
frl stats purge --keep-days 730                # 只保留最近两年日层（0 = 全部删除）
```

### 升级

```bash
systemctl stop frl
frl db check                                   # 升级前：完整性 + 当前 schema 版本
install -m755 frl.new /usr/local/bin/frl       # 换二进制（建议留一份 frl.old 供回滚）
systemctl start frl                            # 启动时自动跑未应用的迁移，不需要手动执行
```

迁移**只增不改**，所以升级是单向的：新版能读旧库，旧版遇到更高的 schema 版本会直接拒绝启动；降级必须连库一起恢复到升级前的备份（见下节「回滚」）。

**迁移冻结约定**（`migrations/`，详见 `AGENTS.md` 4.2）：`0001_init.sql` 已冻结、**一个字节都不能改**（sqlx 校验 checksum，改过的库直接起不来），后续 schema 改动一律新增 `000N_*.sql`；升级只走 `sqlx::migrate!` 自动跑未应用版本，已跑版本记在 `_sqlx_migrations`。

- 启动时若报「由合并前的拆分迁移创建」：该库是 0.1.0 合并迁移之前的拆分母库（`_sqlx_migrations` 里有当前二进制不认识的版本号），**不支持跨这条线升级**——复制整个 `data_dir` 留档，删掉其中 `frl.db`（连同 `-wal` / `-shm`）重新初始化。正常 `0.1.x` 库不会命中（每个已执行版本号都认识）。
- `frl db restore` 先校验备份完整性与 schema 版本（高于本二进制则拒绝）再动现网库；回滚先停服、恢复备份，再换回旧二进制。

### 回滚

```bash
systemctl stop frl
ls data/backups/                                # 文件名是 frl-<unix 秒>.db
frl db restore --in data/backups/frl-1765332000.db --force
install -m755 frl.old /usr/local/bin/frl
systemctl start frl
```

顺序不能反：先恢复库再启动，否则新二进制会把 schema 再升一次。

### 配置快照

```bash
frl config export --out frl-config.json        # 含 token 哈希，按密钥保管
frl config import --in frl-config.json --dry-run
```

换机器时用它搬配置，比搬 `frl.db` 更安全（不带历史日志与在线状态）。

### 国家黑白名单（GeoIP 库）

隧道可以按来源国家放行/拒绝（`allow_countries` / `deny_countries`），判定完全在本地，不联网、不调用外部 API。

国家名单有**两级**：安全策略页的「来源与国家」是全局名单（对所有隧道生效，是合规下限），隧道自己的名单只能在它基础上**收窄**（拒绝取并集、允许取交集）。只想整机对中国大陆开放时，
只配全局一份即可，不必逐条隧道填。

> **两份文件都要放**：只放 `country-v4.csv` 时，所有 IPv6 访客都会因为「国家未知」被
> 允许名单拒掉——这在日志里表现为 `country=unknown`，很容易误判成策略写错。
> `frl geoip status` 在 `v6_rows=0` 且配了名单时会直接告警。

**发行包已内置** `data/geoip/country-v4.csv.gz` / `country-v6.csv.gz`（落盘约 4.7 MB，
解压后约 32 MB）。解压后在包目录直接 `./frl server` 就会按默认 `data_dir=./data` 加载；systemd / Docker 部署把整个 `data/geoip/` 复制到实际 `data_dir/geoip/` 即可。
数据由 DB-IP 提供（CC BY 4.0），包内 `data/geoip/NOTICE.txt` 是必须保留的署名。

加载器同时支持未压缩 `.csv` 和 `.csv.gz`；两者同时存在时优先 `.csv`。压缩文件解压后上限 64 MiB，用来挡住压缩炸弹。

需要更新或固定某个月份时：

```bash
# 方式一：用发行包自带的脚本（PowerShell 5.1+ / 7；默认当月，当月未发布自动回退上个月）
pwsh packaging/fetch-geoip.ps1 -Out data/geoip
pwsh packaging/fetch-geoip.ps1 -Out data/geoip -Month 2026-12

# 方式二：手动下载 DB-IP Lite Country CSV（CC BY 4.0，按月更新）
#    https://download.db-ip.com/free/dbip-country-lite-YYYY-MM.csv.gz
gzip -d dbip-country-lite-*.csv.gz

# 按地址族拆成两个文件（加载器要求单文件单族；表头行会被自动忽略）
sudo -u frl mkdir -p /var/lib/frl/geoip
awk -F, '$1 ~ /:/ {print > "/var/lib/frl/geoip/country-v6.csv"; next}
         {print > "/var/lib/frl/geoip/country-v4.csv"}' dbip-country-lite-*.csv

# 可选：压缩存储（加载器直接读 .csv.gz；同时存在 .csv 时优先未压缩文件）
gzip -9 /var/lib/frl/geoip/country-v4.csv /var/lib/frl/geoip/country-v6.csv

# 校验（不需要管理面）
frl geoip status
frl geoip reload
```

- 发版流水线默认取**当月**数据，当月地址尚未发布时脚本自动回退上个月；不需要任何输入。
  版本号以 `Cargo.toml` 的 `[workspace.package] version` 为准，`v*` 标签必须与之一致。
- 服务端按文件 mtime/size 每 60s 检查一次，换库后自动热重载；重载失败会保留旧快照并告警。
- 已配置国家名单但库缺失/损坏：**服务端拒绝启动**（避免带着「拒绝一切」的规则上线）。
- 未配置国家名单：能力关闭，热路径完全不查表，也不需要这份库。
- 库超过 90 天会提示更新（`frl_geo_db_age_seconds`），不阻断。
- 私网 / 回环等库中无记录的地址在 `allow` 模式下默认放行；未知公网在 `allow` 模式拒绝
  （这是 fail-closed，需要放行未知来源时改用 `deny` 名单）。
- 反代 / CDN 后面的来源 IP 会失真，这种拓扑下不要宣传该能力。

### 让内网服务看到真实访客 IP（PROXY protocol）

端口映射本身是四层透传，内网服务看到的来源 IP 是 **frlc 的地址**。要让日志里出现真实访客 IP，给隧道开 PROXY 注入，并让内网目标监听接受这段前缀：

隧道级开关 `proxy_proto` 取 `none`（默认）/ `v1`（文本）/ `v2`（二进制），仅 tcp、sni 有效。建隧道时在管理面「隧道 → 新建」里选，已有隧道在「隧道编辑」里改；CLI 没有对应子命令。

```nginx
server {
    listen 8080 proxy_protocol;      # 原来的 listen 8080
    set_real_ip_from 10.0.0.5;       # frlc 的地址，只信任它
    real_ip_header proxy_protocol;   # $remote_addr 变成真实 IP（不加则看 $proxy_protocol_addr）
}
```

HAProxy 对应 `bind :8080 accept-proxy`。要点：

- 目标监听没开 `proxy_protocol` 时，这段头会被当成请求行 / TLS 记录，表现为立刻 400 或握手失败。
- 同一内网目标（`target_host:target_port`）的隧道必须使用同一种模式（写库时会拒绝混用），
  否则必有一条被目标当成脏数据。
- 与 GeoIP 一样，frl 前面若还有 CDN / 反代，拿到的是那一跳的地址。

---

## 7. 排障对照表

| 现象                  | 先查什么                                                                           |
| ------------------- | ------------------------------------------------------------------------------ |
| 管理面打不开              | `ss -ltnp \| grep 8080`；是不是只监听了 loopback；`[admin] path` 是否改过（`frl admin path`） |
| 管理面能开、登录 401        | 口令没设或忘了 → `frl admin set-password`；设完需重启才能踢掉旧会话                                |
| 客户端连不上，日志反复「换下一个候选」 | 接入点端口/防火墙；端点勾选了哪些方式（`frl endpoint list`）；`quic` 是否被 UDP 挡住                           |
| 客户端日志出现「服务端证书指纹不匹配」 | 服务端换过证书/换过机器 → 重发接入码（这不是网络问题）                                                  |
| 隧道一直 `stopped`      | 客户端不在线（`/api/sessions` 空）；或客户端没跑、token 失效                                      |
| 隧道 `running` 但连上就断  | 目标端口写错/目标服务没起；`journalctl -u frlc -f` 看客户端侧报错                            |
| 启动报「数据库完整性检查未通过」    | 从 `data_dir/backups/` 挑最近一份 `frl db restore`                                   |
| 启动报端口占用             | 上一个实例没退干净：`ss -ltnp \| grep 8024`，或 systemd 的 `Restart=always` 在抢跑             |
| TLS 握手随机失败          | 服务器时间漂移（`timedatectl`）；自签证书不校有效期，但签名与时钟仍相关                                     |
| 配了国家名单后全被拒         | `frl geoip status` 看库是否加载；`allow` 模式下未知/私网外的来源本就拒绝，改用 `deny` 名单或补库                        |
| 换库后规则没变           | 文件 mtime 未变（用 `cp` 而不是原地覆盖时注意）；`frl geoip reload` 校验，服务端 60s 内自动重载               |

日志：服务端 `journalctl -u frl -f`，客户端 `journalctl -u frlc -f`；  
需要结构化就用 `[log] format = "json"`。systemd 下 stdout/stderr 都进 journald：tracing 日志与线程 panic 的原生堆栈都在里面（`journalctl -u frl | grep -i panic`），轮转由 journald 负责。
Windows 服务模式下日志落 `<exe 目录>\logs\frl.log` 并自行按大小轮转，panic 也写入同一文件，详见 `docs/deployment-windows.md` §2.2。

---

## 8. 不要做的事

- **别把管理面 `bind` 改成 `0.0.0.0` 又不配 TLS/反代**——明文口令过公网。
- **别把接入码写进命令行、脚本参数、CI 变量日志**——它就是凭据。
- **别手改 `migrations/0001_init.sql`**——已冻结（`AGENTS.md` 4.2），改一个字节旧库就起不来；新改动一律新增 `000N_*.sql`，sqlx 校验 checksum。
- **别把 `data_dir` 设成共享盘/NFS**——SQLite 的 WAL 在 NFS 上不可靠。
- **别用 `root` 跑服务端**——unit 里已经限定 `frl` 账户 + `CAP_NET_BIND_SERVICE`，够用。
- **别指望 `frl db backup` 替代异地备份**——同盘快照挡不住磁盘故障。
