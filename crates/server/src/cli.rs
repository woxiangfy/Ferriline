//! 命令行参数定义（仅描述，不含行为）。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// `--version` 输出：`frl <版本> (<短 commit>)`，commit 由 `build.rs` 编入
pub(super) const VERSION: &str =
    concat!(env!("CARGO_PKG_VERSION"), " (", env!("FRL_GIT_COMMIT"), ")");

#[derive(Debug, Parser)]
#[command(
    name = "frl",
    version = VERSION,
    about = "ferriline 反向代理服务端",
    after_help = "客户端是独立二进制 `frlc`，零配置，只需一条接入码：\n  frlc --token \"frl1://...\""
)]
pub(super) struct Cli {
    /// 配置文件路径（默认：可执行文件所在目录的 frl.toml）
    #[arg(long, global = true)]
    pub(super) config: Option<PathBuf>,

    /// 只做配置与自检，不启动服务
    #[arg(long)]
    pub(super) check_config: bool,

    /// 由 Windows 服务控制器拉起时使用（`service install` 会写进服务命令行）
    #[arg(long, hide = true)]
    pub(super) run_as_service: bool,

    #[command(subcommand)]
    pub(super) command: Option<Command>,
}

impl Cli {
    /// 生效的配置文件路径：显式 `--config` 优先，否则用可执行文件所在目录的 `frl.toml`
    pub(super) fn config_path(&self) -> PathBuf {
        self.config
            .clone()
            .unwrap_or_else(crate::config::default_config_path)
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// 启动服务端（默认命令）
    Server,
    /// 客户端列表（登记与发码只在管理面；运行客户端请用独立二进制 frlc）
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
    /// 隧道列表与开关（新增只在管理面）
    Tunnel {
        #[command(subcommand)]
        action: TunnelAction,
    },
    /// 管理面账户
    Admin {
        #[command(subcommand)]
        action: AdminAction,
    },
    /// 隧道定时开关规则（cron：到点只改 tunnels.enabled）
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// 对外 API 令牌（Bearer：/<入口前缀>/v1/*，与 Web 登录会话完全独立）
    ApiToken {
        #[command(subcommand)]
        action: ApiTokenAction,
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
    /// 系统服务：注册 / 卸载 / 启停 / 状态（Windows SCM 与 Linux systemd 同一套命令）
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// 流量聚合数据维护（三档都自动清理，这里用于「立刻清一次」或按需清空）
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
    /// 列出客户端
    List,
}

#[derive(Debug, Subcommand)]
pub(super) enum EndpointAction {
    /// 列出接入点
    List,
    /// 新增接入点（默认勾选 wss / httpupgrade / quic；其余方式显式指定）
    Add {
        #[arg(long)]
        name: String,
        /// 监听地址，如 0.0.0.0:443 或 [::]:443（双栈）；TCP 与 UDP 共用这个端口号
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

/// 隧道定时规则的 CLI（17 册 §7）；校验与写入全部走 `store::schedules` 同一份实现
#[derive(Debug, Clone, Subcommand)]
pub(super) enum ScheduleAction {
    /// 列出规则（含停用；可按隧道过滤）
    List {
        /// 只看某条隧道：`<client>/<name>`
        #[arg(long)]
        tunnel: Option<String>,
    },
    /// 新增规则
    Add {
        /// 隧道：`<client>/<name>`
        #[arg(long)]
        tunnel: String,
        /// cron 表达式（5 段分钟；6 段秒级用于验证，按服务器本地时区）
        #[arg(long)]
        cron: String,
        /// 到点动作：on / off / toggle
        #[arg(long, value_parser = ["on", "off", "toggle"])]
        action: String,
        /// 备注（最长 200 字符）
        #[arg(long, default_value = "")]
        note: String,
        /// 创建为停用状态（不排期；之后用 `set <id> --enable` 启用）
        #[arg(long)]
        disabled: bool,
    },
    /// 修改规则（只改给出的字段）
    Set {
        /// 规则 id
        id: i64,
        /// 新的 cron 表达式
        #[arg(long)]
        cron: Option<String>,
        /// 新的动作：on / off / toggle
        #[arg(long, value_parser = ["on", "off", "toggle"])]
        action: Option<String>,
        /// 新的备注（传空串清空）
        #[arg(long)]
        note: Option<String>,
        /// 启用规则（重新排期）
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// 停用规则（清空下次执行）
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
    },
    /// 删除规则
    Rm {
        /// 规则 id
        id: i64,
    },
    /// 立即执行一次（应用动作，不推进 next_run_at、不改 last_*）
    Run {
        /// 规则 id
        id: i64,
    },
    /// 全局暂停定时（等价 `frl setting set tunnel_schedule_enabled 0`）
    Pause,
    /// 全局恢复定时（等价 `frl setting set tunnel_schedule_enabled 1`）
    Resume,
}

#[derive(Debug, Subcommand)]
pub(super) enum ApiTokenAction {
    /// 新建令牌（明文只显示一次；默认 90 天有效）
    Create {
        /// 令牌名称（唯一，1–64 字符）
        #[arg(long)]
        name: String,
        /// 权限范围，可重复指定：health:read / metrics:read / tunnels:read / tunnels:write /
        /// logs:read / audit:read / security:read / security:write（按实体严格独立、不隐含）
        #[arg(long = "scope", required = true)]
        scope: Vec<String>,
        /// 有效天数；省略 = 90 天，0 = 长期有效（风险自担）
        #[arg(long)]
        expires_days: Option<i64>,
    },
    /// 列出令牌（不含明文与哈希）
    List,
    /// 吊销令牌（id 或名称）
    Revoke {
        /// 令牌 id 或名称
        target: String,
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

#[derive(Debug, Clone, Subcommand)]
pub(super) enum ServiceAction {
    /// 注册为系统服务（已存在时原地更新启动参数，不删除重建）
    Install {
        /// 启动类型：auto | manual | disabled（首次安装默认 auto；已安装时不指定则保持现状）
        #[arg(long, value_parser = ["auto", "manual", "disabled"])]
        start_type: Option<String>,
    },
    /// 卸载服务（先停止再删除）
    Uninstall,
    /// 启动服务
    Start,
    /// 停止服务（优雅退出：GoAway + 会话收尾）
    Stop,
    /// 重启服务
    Restart,
    /// 查看服务状态与启动类型
    Status,
}

#[derive(Debug, Subcommand)]
pub(super) enum StatsAction {
    /// 删除 N 天之前的日层聚合（0 = 全部删除；三档平时由维护任务按保留期自动清理）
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
pub(super) enum TunnelAction {
    /// 列出隧道
    List,
    /// 启用隧道
    Enable { client: String, name: String },
    /// 禁用隧道
    Disable { client: String, name: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// 建客户端与建隧道只走管理面（策略闸门与审计都在那里）。
    /// CLI 只剩 list / enable / disable，不得再长回 `add`——两边各写一套必然漂移。
    #[test]
    fn provisioning_subcommands_are_gone() {
        assert!(Cli::try_parse_from(["frl", "client", "list"]).is_ok());
        assert!(Cli::try_parse_from(["frl", "client", "add", "--name", "laptop"]).is_err());
        assert!(Cli::try_parse_from(["frl", "tunnel", "list"]).is_ok());
        assert!(Cli::try_parse_from(["frl", "tunnel", "enable", "a", "t"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "frl",
                "tunnel",
                "add",
                "--client",
                "a",
                "--name",
                "t",
                "--target",
                "127.0.0.1:22",
            ])
            .is_err()
        );
    }

    /// `--version` 必须带上包版本与构建时的短 commit（发布现场据此对上提交）
    #[test]
    fn version_includes_package_version_and_short_commit() {
        use clap::CommandFactory;
        let rendered = Cli::command().render_version();
        assert!(
            rendered.starts_with(&format!("frl {}", env!("CARGO_PKG_VERSION"))),
            "{rendered}"
        );
        assert!(rendered.contains(env!("FRL_GIT_COMMIT")), "{rendered}");
    }

    /// `frl schedule` 子命令：CRUD / 立即执行 / 全局暂停恢复都能解析；非法动作与互斥开关被拒。
    #[test]
    fn schedule_subcommands_parse() {
        assert!(Cli::try_parse_from(["frl", "schedule", "list"]).is_ok());
        assert!(Cli::try_parse_from(["frl", "schedule", "list", "--tunnel", "a/t"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "frl",
                "schedule",
                "add",
                "--tunnel",
                "a/t",
                "--cron",
                "0 8 * * *",
                "--action",
                "on",
                "--note",
                "早班",
                "--disabled",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "frl",
                "schedule",
                "add",
                "--tunnel",
                "a/t",
                "--cron",
                "0 8 * * *",
                "--action",
                "bogus",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "frl",
                "schedule",
                "set",
                "3",
                "--cron",
                "*/5 * * * *",
                "--action",
                "toggle",
                "--enable",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["frl", "schedule", "set", "3", "--enable", "--disable"]).is_err()
        );
        assert!(Cli::try_parse_from(["frl", "schedule", "rm", "3"]).is_ok());
        assert!(Cli::try_parse_from(["frl", "schedule", "run", "3"]).is_ok());
        assert!(Cli::try_parse_from(["frl", "schedule", "pause"]).is_ok());
        assert!(Cli::try_parse_from(["frl", "schedule", "resume"]).is_ok());
    }

    /// 服务子命令不依赖配置与库；`--start-type` 只接受三个取值。
    #[test]
    fn service_subcommand_parses() {
        assert!(Cli::try_parse_from(["frl", "service", "status"]).is_ok());
        assert!(
            Cli::try_parse_from(["frl", "service", "install", "--start-type", "manual"]).is_ok()
        );
        assert!(
            Cli::try_parse_from(["frl", "service", "install", "--start-type", "always"]).is_err()
        );
        // 不指定必须解析成 None：否则重复 install 会把手工设成手动的服务改回自启
        let cli = Cli::try_parse_from(["frl", "service", "install"]).unwrap();
        match cli.command {
            Some(Command::Service {
                action: ServiceAction::Install { start_type },
            }) => assert!(start_type.is_none()),
            other => panic!("意外的解析结果: {other:?}"),
        }
        // 服务控制器写入的命令行：--run-as-service 在前，其余参数照常解析
        assert!(
            Cli::try_parse_from(["frl", "--run-as-service", "--config", "frl.toml", "server"])
                .is_ok()
        );
    }

    /// 省略 `--config` 时取**可执行文件所在目录**的 frl.toml，而不是当前工作目录
    #[test]
    fn config_defaults_to_next_to_the_exe() {
        let cli = Cli::try_parse_from(["frl"]).unwrap();
        assert!(
            cli.config.is_none(),
            "未指定时必须保持 None，交给 config_path 解析"
        );
        let resolved = cli.config_path();
        assert!(
            resolved.is_absolute(),
            "默认路径必须是绝对路径: {resolved:?}"
        );
        assert!(resolved.ends_with("frl.toml"));
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert_eq!(resolved.parent().unwrap().to_path_buf(), exe_dir);
    }

    /// 显式 `--config` 原样生效（相对路径仍按调用者的 cwd 解析）
    #[test]
    fn explicit_config_wins() {
        let cli = Cli::try_parse_from(["frl", "--config", "/etc/frl/frl.toml"]).unwrap();
        assert_eq!(cli.config_path(), PathBuf::from("/etc/frl/frl.toml"));
    }
}
