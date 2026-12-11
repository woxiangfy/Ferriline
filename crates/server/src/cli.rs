//! 命令行参数定义（仅描述，不含行为）。

use std::path::PathBuf;

use crate::config::DEFAULT_CONFIG_PATH;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "frl",
    version,
    about = "ferriline 反向代理服务端",
    after_help = "客户端是独立二进制 `frl-client`，零配置，只需一条接入码：\n  frl-client --token \"frl1://...\""
)]
pub(super) struct Cli {
    /// 配置文件路径
    #[arg(long, global = true, default_value = DEFAULT_CONFIG_PATH)]
    pub(super) config: PathBuf,

    /// 只做配置与自检，不启动服务
    #[arg(long)]
    pub(super) check_config: bool,

    #[command(subcommand)]
    pub(super) command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// 启动服务端（默认命令）
    Server,
    /// 客户端管理（登记身份与接入码；运行客户端请用独立二进制 frl-client）
    Client {
        #[command(subcommand)]
        action: ClientAction,
    },
    /// 接入点管理（ADR-015：一个端口 + 它允许的接入方式，同端口可同时开 TCP 与 UDP）
    Endpoint {
        #[command(subcommand)]
        action: EndpointAction,
    },
    /// 设置项管理
    Setting {
        #[command(subcommand)]
        action: SettingAction,
    },
    /// 隧道管理
    Tunnel {
        #[command(subcommand)]
        action: TunnelAction,
    },
    /// 管理面账户
    Admin {
        #[command(subcommand)]
        action: AdminAction,
    },
    /// 配置导出/导入（DB 备份与迁移；M7）
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// 数据库快照：备份 / 恢复 / 校验（恢复前必须先停止服务端）
    Db {
        #[command(subcommand)]
        action: DbAction,
    },
    /// 流量聚合数据维护（日层不自动清理，靠这里手动清）
    Stats {
        #[command(subcommand)]
        action: StatsAction,
    },
    /// GeoIP 库（数据面国家黑白名单；本地文件，不联网）
    Geoip {
        #[command(subcommand)]
        action: GeoipAction,
    },
    /// 内置 echo 服务（端到端测试用，替代 nc）
    Echo {
        /// 监听地址
        #[arg(long, default_value = "127.0.0.1:19000")]
        listen: String,
        /// 使用 UDP（默认 TCP）
        #[arg(long)]
        udp: bool,
    },
    /// 内置 UDP 收发+校验客户端（端到端测试用）
    UdpBench {
        /// 目标地址（通常是 UDP 隧道对外端口）
        #[arg(long)]
        addr: String,
        /// 每个会话发送的包数
        #[arg(long, default_value_t = 1000)]
        count: usize,
        /// 单包载荷字节数（含 8 字节序号）
        #[arg(long, default_value_t = 512)]
        size: usize,
        /// 并发会话数（每个会话独立源端口）
        #[arg(long, default_value_t = 1)]
        sessions: usize,
    },
    /// 内置吞吐+校验客户端（端到端测试用，替代 nc）
    Bench {
        /// 目标地址（通常是隧道对外端口）
        #[arg(long)]
        addr: String,
        /// 每条连接发送并校验的字节数
        #[arg(long, default_value_t = 100 * 1024 * 1024)]
        bytes: u64,
        /// 并发连接数
        #[arg(long, default_value_t = 1)]
        conns: usize,
        /// 单次读写块大小
        #[arg(long, default_value_t = 32 * 1024)]
        chunk: usize,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ClientAction {
    /// 新增客户端并打印接入码（只展示一次）
    Add {
        #[arg(long)]
        name: String,
        /// 首次接入截止：多少小时内必须接入（0=不限）
        #[arg(long, default_value_t = 0)]
        enroll_ttl_hours: u64,
        /// 凭据有效期：多少天后失效（0=不限）
        #[arg(long, default_value_t = 0)]
        token_ttl_days: u64,
        #[arg(long)]
        remark: Option<String>,
    },
    /// 列出客户端
    List,
}

#[derive(Debug, Subcommand)]
pub(super) enum EndpointAction {
    /// 列出接入点
    List,
    /// 新增接入点（默认勾选全部加密方式；明文要显式指定）
    Add {
        #[arg(long)]
        name: String,
        /// 监听地址，如 0.0.0.0:443（TCP 与 UDP 共用这个端口号）
        #[arg(long)]
        listen: String,
        /// 允许的接入方式，逗号分隔：tls,wss,httpupgrade,quic,tcp,ws
        #[arg(long)]
        methods: Option<String>,
    },
    /// 删除接入点
    Remove { id: i64 },
    /// 启用接入点
    Enable { id: i64 },
    /// 禁用接入点
    Disable { id: i64 },
    /// 改接入点监听地址
    Listen { id: i64, listen: String },
    /// 改允许的接入方式（逗号分隔，覆盖原集合）
    Methods { id: i64, methods: String },
    /// 换服务器级握手路径（路径被扫到时的应急手段；旧接入码会失效）
    RotatePath,
}

#[derive(Debug, Subcommand)]
pub(super) enum SettingAction {
    /// 列出设置项
    List,
    /// 写入设置项（如 public_host）
    Set { key: String, value: String },
}

#[derive(Debug, Subcommand)]
pub(super) enum AdminAction {
    /// 设置管理员口令（省略 --password 则交互输入）
    SetPassword {
        #[arg(long)]
        password: Option<String>,
    },
    /// 清除管理员口令（清除后管理面无法登录）
    ClearPassword,
    /// 打印管理面入口路径（直接读本地文件，不启动服务、不走 HTTP）
    Path {
        /// 重新生成随机前缀（旧链接立即失效；仅 [admin] path = "auto" 时可用）
        #[arg(long)]
        reset: bool,
        /// 打印现成的探针/抓取配置片段：docker | k8s | prometheus
        #[arg(long, value_name = "TARGET")]
        hint: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ConfigAction {
    /// 导出为 JSON（含 token 哈希，等同凭据，请按密钥保管）
    Export {
        /// 输出文件（默认 frl-config.json）
        #[arg(long, default_value = "frl-config.json")]
        out: PathBuf,
    },
    /// 从 JSON 导入（按名字 upsert，冲突项跳过）
    Import {
        /// 输入文件
        #[arg(long = "in")]
        input: PathBuf,
        /// 只打印将要导入的条目数，不写库
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub(super) enum DbAction {
    /// 立即生成一份一致性快照（VACUUM INTO，不需要停服）
    Backup {
        /// 备份目录（默认 data_dir/backups）
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 用备份覆盖当前数据库（**必须先停止服务端**）
    Restore {
        /// 备份文件
        #[arg(long = "in")]
        input: PathBuf,
        /// 允许覆盖已存在的数据库
        #[arg(long)]
        force: bool,
    },
    /// 校验数据库或备份：完整性检查 + schema 版本
    Check {
        /// 目标文件（默认当前 data_dir/frl.db）
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum StatsAction {
    /// 删除 N 天之前的日层聚合（0 = 全部删除；分钟/小时层由服务自动清理）
    Purge {
        /// 保留最近多少天
        #[arg(long, default_value_t = 365)]
        keep_days: i64,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum GeoipAction {
    /// 打印库文件路径、行数、库日期与健康状态
    Status,
    /// 重新加载并校验库文件（改完文件后执行；服务端也会按 mtime 自动热重载）
    Reload,
}

#[derive(Debug, Subcommand)]
// `Add` 有十余个字段，远大于 Enable/Disable；装箱只为一个 clap 参数结构体换来间接层，
// 不值得，这里直接放行
#[allow(clippy::large_enum_variant)]
pub(super) enum TunnelAction {
    /// 新增隧道
    Add {
        /// 客户端名称
        #[arg(long)]
        client: String,
        /// 隧道名称（同一客户端内唯一）
        #[arg(long)]
        name: String,
        /// 隧道类型：tcp | udp | sni
        #[arg(long, default_value = "tcp")]
        kind: String,
        /// sni 隧道按该主机名分流（kind=sni 时必填）
        #[arg(long)]
        sni_host: Option<String>,
        /// 来源白名单（逗号分隔 CIDR，空 = 不限）
        #[arg(long)]
        allow_cidrs: Option<String>,
        /// 来源黑名单（逗号分隔 CIDR，优先于白名单）
        #[arg(long)]
        deny_cidrs: Option<String>,
        /// 允许的国家（ISO 3166-1 alpha-2，逗号分隔，空 = 不限）
        #[arg(long)]
        allow_countries: Option<String>,
        /// 拒绝的国家（逗号分隔，优先于允许列表）
        #[arg(long)]
        deny_countries: Option<String>,
        /// 每方向限速 KB/s（0 = 不限）
        #[arg(long, default_value_t = 0)]
        rate_kbps: i64,
        /// PROXY protocol 注入：none | v1 | v2（仅 tcp/sni；目标需开启 proxy_protocol）
        #[arg(long, default_value = "none")]
        proxy_proto: String,
        /// 对外端口；留空则在设置项的端口区间内自动分配
        #[arg(long)]
        port: Option<u16>,
        /// 目标地址，如 127.0.0.1:22
        #[arg(long)]
        target: String,
    },
    /// 列出隧道
    List,
    /// 启用隧道
    Enable { client: String, name: String },
    /// 禁用隧道
    Disable { client: String, name: String },
}
